use crate::cas::{
    BlobRole, CasEntry, CasError, CasStore, MAX_TOOL_OUTPUT_ARTIFACT_BYTES, MutationBlobInput,
};
use crate::checkpoint::{
    AnthropicThinkingSelection, Checkpoint, CheckpointPurpose, GeminiThinkingSelection,
    SessionCollaborationMode, SessionDescriptor, SessionLineage, decode_descriptor,
    encode_descriptor, workspace_binding,
};
use crate::mutation::{
    MutationPrepareStage, OrphanBlob, PendingBlob, PendingMutation, PrepareMutationOutcome,
    PrepareMutationRequest, StartupRecoveryReport, UnknownCasEntry,
};
use crate::recovery_codec::{
    ProposalMap, StoredCasBlobReferenceV2, StoredInputImageOriginV1, decode_event, decode_ledger,
    decode_stored_input_attachments_v1, encode_event, encode_ledger,
    encode_stored_input_attachments_v1, hook_intent_proposal,
};
use codepursuit_core::{
    CasBlobReferenceV1, CasSensitivity, ContextAttachmentReader, ExecutionEventRecord,
    ExecutionTransaction, ExpectedWorkspaceBaseV1, InputAttachment, InputAttachmentLineRange,
    InputAttachmentPath, InputAttachmentSelection, InputConsumption, JournalCommit,
    ManagedMutationConflictReason, ManagedMutationRecordV1, ManagedMutationRecoveryReason,
    ModelContextLimits, ProviderModelIdentity, ReducerAction, ReducerCommand, Reduction,
    ReplayError, ReplayedRuntimeState, RuntimeJournal, RuntimePortError, RuntimePortErrorKind,
    SemanticLedgerEntry, SessionState, Sha256Digest, TurnInputSource, WorkspaceRootBindingV1,
    reduce, replay_records,
};
use codepursuit_protocol::{
    CANONICAL_DIGEST_INPUT_VERSION_V1, CheckpointId, CommandId, ContextEpoch,
    DURABLE_EVENT_SCHEMA_VERSION, DurableEvent, EffectId, EventId, EventSequence, EventTimestamp,
    LocalShellOutcomeCommittedPayload, LocalShellStartedPayload, MAX_TOOL_IMAGE_BYTES,
    ModelAttemptId, ReviewOutcomeCommittedPayload, ReviewStartedPayload, Revision, SchemaVersion,
    SessionId, TimestampSource, ToolImageReference, ToolOutputReference, ToolOutputStream,
    ToolResult, ToolResultSensitivity, TurnId, WorkspaceMutationId,
};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(test)]
mod ancestry_tests;
mod backup;
mod backup_children;
#[cfg(test)]
mod capacity_tests;
mod coding_guidance;
mod coding_output;
pub(super) mod coding_tasks;
mod delete;
mod mcp_result;
mod provider_output;
mod research_result;
mod restore;
mod resume;
mod session_catalog;
mod web_source;
pub use backup::{DatabaseBackupSummary, backup_database, validate_database_backup};
pub use backup_children::{BackupChildPresence, BackupChildReference};
pub use coding_guidance::{
    CodingGuidanceAcceptance, CodingGuidanceObservation, CodingGuidanceReadRequest,
    read_coding_guidance,
};
pub use coding_output::{
    CodingApprovalFeedback, CodingApprovalFeedbackRequest, CodingCheckOutput,
    CodingCheckOutputRequest, CodingCheckRecord, CodingCheckRecordRequest, CodingInvocation,
    read_coding_approval_feedback, read_coding_check_output, read_coding_check_record,
    read_stopped_coding_descriptor,
};
pub use coding_tasks::{
    BackgroundCodingDispatchBarrier, BackgroundCodingFileIdentity,
    BackgroundCodingMaterializationPolicy, BackgroundCodingObjectFormat, BackgroundCodingRoot,
    BackgroundCodingRootLifetime, BackgroundCodingRootSpec, BackgroundCodingSetupPhase,
    BackgroundCodingTask, BackgroundCodingTaskSpec, BackgroundCodingTaskState,
    MAX_BACKGROUND_CODING_TASKS,
};
pub use delete::{
    DeleteCasCandidate, DeleteChildDatabaseInfo, DeleteChildDatabaseRoot, DeleteChildKind,
    DeleteChildRef, DeleteChildReference, DeleteSessionSummary, DeleteUnresolvedKind,
    DeleteUnresolvedSummary, PendingChildCandidate, PendingCodingRootCandidate,
    PendingSessionDelete, SessionDeleteCleanupProgress, SessionDeletePreview, SessionDeleteScope,
    unlink_bound_cas_candidate,
};
pub use mcp_result::{MAX_MCP_RESULT_READ_BYTES, MIN_MCP_RESULT_READ_BYTES, McpResultPage};
pub use provider_output::{
    MAX_PROVIDER_OUTPUT_READ_BYTES, MIN_PROVIDER_OUTPUT_READ_BYTES, ProviderOutputPage,
    ProviderOutputRecord,
};
pub use research_result::{
    CommittedTurnAnswer, ResearchAnswerItem, ResearchInvocation, read_committed_turn_answer,
};
pub use resume::JournalOpen;
use resume::Replay;
pub use session_catalog::{
    SessionCatalogCursor, SessionCatalogDirection, SessionCatalogPage, SessionCatalogReader,
    SessionCheckPreview, SessionResumePreview,
};
pub use web_source::{MAX_WEB_SOURCE_READ_BYTES, MIN_WEB_SOURCE_READ_BYTES, WebSourcePage};

pub const DATABASE_SCHEMA_VERSION: u32 = 35;
pub const SQLITE_BUSY_TIMEOUT_MS: u64 = 750;
pub const MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS: u64 = 86_400_000;
const BACKGROUND_PROCESS_TASK_UNKNOWN_INDEX_SQL: &str = "CREATE INDEX background_process_tasks_unknown_by_session ON background_process_tasks(session_id) WHERE state = 'outcome_unknown';";
const QUEUED_INPUT_ACCEPTANCE_INDEX_SQL: &str = "CREATE INDEX runtime_commands_by_started_queue ON runtime_commands(session_id, started_queue_id) WHERE started_queue_id IS NOT NULL;";
const EXECUTION_EVENTS_BY_ATTEMPT_INDEX_SQL: &str = "CREATE INDEX execution_events_by_attempt ON execution_events(session_id, json_extract(payload_json, '$.payload.attempt_id'), sequence) WHERE json_extract(payload_json, '$.payload.attempt_id') IS NOT NULL;";
pub const DEFAULT_TOOL_OUTPUT_PAGE_BYTES: u32 = 4 * 1024;
pub const MAX_TOOL_OUTPUT_PAGE_BYTES: u32 = 8 * 1024;
/// Durable interactive input is intentionally bounded independently of the
/// conversation ledger.  The limit is local policy, not a user setting.
pub const MAX_FOLLOW_UP_QUEUE_ITEMS: usize = 64;
pub const MAX_FOLLOW_UP_QUEUE_CONTENT_BYTES: usize = 256 * 1024;
const MAX_SESSION_INPUT_DRAFT_BYTES: usize = codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES;
pub const MAX_RECOVERED_INPUTS: usize = 64;
pub const MAX_RECOVERED_INPUT_BYTES: usize = 256 * 1024;
pub const MAX_INPUT_MATERIALS: usize = 64;
pub const MAX_INPUT_MATERIAL_BYTES: usize = codepursuit_core::MAX_INPUT_MATERIAL_BYTES;
pub const MAX_BACKGROUND_PROCESS_TASKS: usize = 4;
// Stable SQLite application ID for the canonical database format.
const DATABASE_APPLICATION_ID: i32 = 0x534b_4549;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowUpQueueKind {
    FollowUp,
    Guidance,
}

impl FollowUpQueueKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::FollowUp => "follow_up",
            Self::Guidance => "guidance",
        }
    }

    fn from_str(value: &str) -> Result<Self, SqliteJournalError> {
        match value {
            "follow_up" => Ok(Self::FollowUp),
            "guidance" => Ok(Self::Guidance),
            other => Err(SqliteJournalError::CorruptDatabase {
                detail: format!("unknown follow-up queue kind {other:?}"),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowUpQueueEntry {
    pub queue_id: String,
    pub kind: FollowUpQueueKind,
    pub input: String,
    /// The editable source selections restored by queue recall.
    pub attachments: Vec<InputAttachmentSelection>,
    /// The admission-time content snapshot used when this item is sent.
    pub captured_attachments: Vec<InputAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInputDraft {
    pub version: u64,
    pub input: String,
    pub attachments: Vec<InputAttachmentSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryEditSnapshot {
    pub recovery_id: String,
    pub base_version: u64,
    pub edit_version: u64,
    pub input: String,
    pub attachments: Vec<InputAttachmentSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalInputMaterial {
    pub material_id: String,
    pub source_blob: CasBlobReferenceV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveredInputState {
    Rejected,
    Pending,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAttempt {
    StartTurn {
        command_id: CommandId,
        turn_id: TurnId,
    },
    Guidance {
        command_id: CommandId,
        turn_id: TurnId,
    },
    Enqueue {
        queue_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredInput {
    pub recovery_id: String,
    pub version: u64,
    pub input: String,
    pub attachments: Vec<InputAttachmentSelection>,
    pub captured_attachments: Vec<InputAttachment>,
    pub state: RecoveredInputState,
    pub attempt: InputAttempt,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputSubmission {
    pub attempt: InputAttempt,
    pub source: Option<InputConsumption>,
    pub state: RecoveredInputState,
    pub reason: Option<String>,
    pub captured_attachments: Vec<InputAttachment>,
}

/// A user request that started a Turn in the Session's effective history.
/// The display fields are previews; forking revalidates the identity and reads
/// the accepted input and attachments from the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionForkRequest {
    pub session_id: SessionId,
    pub revision: Revision,
    pub ledger_index: usize,
    pub turn_id: TurnId,
    pub input: String,
    pub attachment_count: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum StoredFollowUpAttachmentV1 {
    WholeFile(String),
    Material(StoredMaterialSelectionV1),
    FixedImage(StoredFixedImageSelectionV1),
    Lines(StoredFollowUpAttachmentLinesV1),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StoredFixedImageSelectionV1 {
    FixedImage {
        path: String,
        blob: StoredCasBlobReferenceV2,
        image_origin: StoredInputImageOriginV1,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StoredMaterialSelectionV1 {
    Material {
        path: String,
        source_blob: StoredCasBlobReferenceV2,
        byte_start: usize,
        byte_end: usize,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredFollowUpAttachmentLinesV1 {
    path: String,
    line_start: u32,
    line_end: u32,
    expected_sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredFollowUpQueueAttachmentsV1 {
    selections: Vec<StoredFollowUpAttachmentV1>,
    captured: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StoredInputAttempt {
    StartTurn { command_id: String, turn_id: String },
    Guidance { command_id: String, turn_id: String },
    Enqueue { queue_id: String },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRecoveredInput {
    attachments: StoredFollowUpQueueAttachmentsV1,
    state: String,
    attempt: StoredInputAttempt,
    reason: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StoredSubmissionSource {
    None,
    Composer { version: u64 },
    Recovery { recovery_id: String, version: u64 },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredInputSubmission {
    attempt: StoredInputAttempt,
    source: StoredSubmissionSource,
    state: String,
    reason: Option<String>,
    captured_attachments: serde_json::Value,
}

fn encode_input_submission(
    recovery_id: &str,
    version: u64,
    submission: &InputSubmission,
) -> Result<String, SqliteJournalError> {
    let attempt = match &submission.attempt {
        InputAttempt::StartTurn {
            command_id,
            turn_id,
        } => StoredInputAttempt::StartTurn {
            command_id: command_id.as_str().to_owned(),
            turn_id: turn_id.as_str().to_owned(),
        },
        InputAttempt::Guidance {
            command_id,
            turn_id,
        } => StoredInputAttempt::Guidance {
            command_id: command_id.as_str().to_owned(),
            turn_id: turn_id.as_str().to_owned(),
        },
        InputAttempt::Enqueue { queue_id } if !queue_id.is_empty() => StoredInputAttempt::Enqueue {
            queue_id: queue_id.clone(),
        },
        InputAttempt::Enqueue { .. } => return Err(input_conflict("input identity is empty")),
    };
    let source = match &submission.source {
        None => StoredSubmissionSource::None,
        Some(InputConsumption::Composer { version }) => {
            StoredSubmissionSource::Composer { version: *version }
        }
        Some(InputConsumption::Recovery {
            recovery_id: id,
            version: base,
        }) if id == recovery_id && *base == version => StoredSubmissionSource::Recovery {
            recovery_id: id.clone(),
            version: *base,
        },
        _ => {
            return Err(input_conflict(
                "invalid submission source or recovery binding",
            ));
        }
    };
    let state = match submission.state {
        RecoveredInputState::Pending => "pending",
        RecoveredInputState::Rejected => "rejected",
        RecoveredInputState::Unknown => "unknown",
    };
    let stored = StoredInputSubmission {
        attempt,
        source,
        state: state.to_owned(),
        reason: submission.reason.clone(),
        captured_attachments: encode_stored_input_attachments_v1(&submission.captured_attachments)
            .map_err(|error| SqliteJournalError::Codec {
                detail: error.to_string(),
            })?,
    };
    serde_json::to_string(&stored).map_err(|error| SqliteJournalError::Codec {
        detail: error.to_string(),
    })
}

fn decode_input_submission(
    recovery_id: &str,
    version: u64,
    json: &str,
) -> Result<InputSubmission, SqliteJournalError> {
    let stored: StoredInputSubmission =
        serde_json::from_str(json).map_err(|error| SqliteJournalError::Codec {
            detail: format!("input submission is invalid: {error}"),
        })?;
    let attempt = match stored.attempt {
        StoredInputAttempt::StartTurn {
            command_id,
            turn_id,
        } => InputAttempt::StartTurn {
            command_id: CommandId::new(command_id).map_err(|error| corrupt(error.to_string()))?,
            turn_id: TurnId::new(turn_id).map_err(|error| corrupt(error.to_string()))?,
        },
        StoredInputAttempt::Guidance {
            command_id,
            turn_id,
        } => InputAttempt::Guidance {
            command_id: CommandId::new(command_id).map_err(|error| corrupt(error.to_string()))?,
            turn_id: TurnId::new(turn_id).map_err(|error| corrupt(error.to_string()))?,
        },
        StoredInputAttempt::Enqueue { queue_id } if !queue_id.is_empty() => {
            InputAttempt::Enqueue { queue_id }
        }
        StoredInputAttempt::Enqueue { .. } => {
            return Err(corrupt("empty submission queue identity"));
        }
    };
    let source = match stored.source {
        StoredSubmissionSource::None => None,
        StoredSubmissionSource::Composer { version } => {
            Some(InputConsumption::Composer { version })
        }
        StoredSubmissionSource::Recovery {
            recovery_id: id,
            version: base,
        } if id == recovery_id && base == version => Some(InputConsumption::Recovery {
            recovery_id: id,
            version: base,
        }),
        StoredSubmissionSource::Recovery { .. } => {
            return Err(corrupt("submission recovery binding differs from its row"));
        }
    };
    let state = match stored.state.as_str() {
        "pending" => RecoveredInputState::Pending,
        "rejected" => RecoveredInputState::Rejected,
        "unknown" => RecoveredInputState::Unknown,
        _ => return Err(corrupt("unknown input submission state")),
    };
    Ok(InputSubmission {
        attempt,
        source,
        state,
        reason: stored.reason,
        captured_attachments: decode_stored_input_attachments_v1(stored.captured_attachments)
            .map_err(|error| SqliteJournalError::Codec {
                detail: error.to_string(),
            })?,
    })
}

fn input_conflict(detail: impl Into<String>) -> SqliteJournalError {
    SqliteJournalError::InputVersionConflict {
        detail: detail.into(),
    }
}

fn check_recovered_record_size(
    input: &RecoveredInput,
    payload: &str,
    submission: &str,
) -> Result<(), SqliteJournalError> {
    if input
        .input
        .len()
        .saturating_add(input.recovery_id.len())
        .saturating_add(payload.len())
        .saturating_add(submission.len())
        > MAX_RECOVERED_INPUT_BYTES
    {
        return Err(SqliteJournalError::RecoveredInputContentTooLarge {
            maximum: MAX_RECOVERED_INPUT_BYTES,
        });
    }
    Ok(())
}

fn project_submission(mut input: RecoveredInput, submission: &InputSubmission) -> RecoveredInput {
    input.attempt = submission.attempt.clone();
    input.state = submission.state;
    input.reason = submission.reason.clone();
    input.captured_attachments = submission.captured_attachments.clone();
    input
}

fn encode_recovered_input(input: &RecoveredInput) -> Result<String, SqliteJournalError> {
    validate_input_selections(&input.attachments)?;
    if input.input.len() > MAX_SESSION_INPUT_DRAFT_BYTES {
        return Err(SqliteJournalError::RecoveredInputContentTooLarge {
            maximum: MAX_SESSION_INPUT_DRAFT_BYTES,
        });
    }
    let state = match input.state {
        RecoveredInputState::Rejected => "rejected",
        RecoveredInputState::Pending => "pending",
        RecoveredInputState::Unknown => "unknown",
    };
    let attempt = match &input.attempt {
        InputAttempt::StartTurn {
            command_id,
            turn_id,
        } => StoredInputAttempt::StartTurn {
            command_id: command_id.as_str().to_owned(),
            turn_id: turn_id.as_str().to_owned(),
        },
        InputAttempt::Guidance {
            command_id,
            turn_id,
        } => StoredInputAttempt::Guidance {
            command_id: command_id.as_str().to_owned(),
            turn_id: turn_id.as_str().to_owned(),
        },
        InputAttempt::Enqueue { queue_id } => StoredInputAttempt::Enqueue {
            queue_id: queue_id.clone(),
        },
    };
    if input.recovery_id.is_empty()
        || matches!(&input.attempt, InputAttempt::Enqueue { queue_id } if queue_id.is_empty())
    {
        return Err(SqliteJournalError::InputVersionConflict {
            detail: "input identity is empty".to_owned(),
        });
    }
    let payload = StoredRecoveredInput {
        attachments: StoredFollowUpQueueAttachmentsV1 {
            selections: input
                .attachments
                .iter()
                .map(StoredFollowUpAttachmentV1::from)
                .collect(),
            captured: encode_stored_input_attachments_v1(&input.captured_attachments).map_err(
                |error| SqliteJournalError::Codec {
                    detail: error.to_string(),
                },
            )?,
        },
        state: state.to_owned(),
        attempt,
        reason: input.reason.clone(),
    };
    let json = serde_json::to_string(&payload).map_err(|error| SqliteJournalError::Codec {
        detail: error.to_string(),
    })?;
    if input
        .input
        .len()
        .saturating_add(input.recovery_id.len())
        .saturating_add(json.len())
        > MAX_RECOVERED_INPUT_BYTES
    {
        return Err(SqliteJournalError::RecoveredInputContentTooLarge {
            maximum: MAX_RECOVERED_INPUT_BYTES,
        });
    }
    Ok(json)
}

fn decode_recovered_input(
    recovery_id: String,
    version: i64,
    input: String,
    payload: &str,
) -> Result<RecoveredInput, SqliteJournalError> {
    let stored: StoredRecoveredInput =
        serde_json::from_str(payload).map_err(|error| SqliteJournalError::Codec {
            detail: format!("recovered input is invalid: {error}"),
        })?;
    let state = match stored.state.as_str() {
        "rejected" => RecoveredInputState::Rejected,
        "pending" => RecoveredInputState::Pending,
        "unknown" => RecoveredInputState::Unknown,
        _ => return Err(corrupt("unknown recovered input state")),
    };
    let attempt = match stored.attempt {
        StoredInputAttempt::StartTurn {
            command_id,
            turn_id,
        } => InputAttempt::StartTurn {
            command_id: CommandId::new(command_id).map_err(|error| corrupt(error.to_string()))?,
            turn_id: TurnId::new(turn_id).map_err(|error| corrupt(error.to_string()))?,
        },
        StoredInputAttempt::Guidance {
            command_id,
            turn_id,
        } => InputAttempt::Guidance {
            command_id: CommandId::new(command_id).map_err(|error| corrupt(error.to_string()))?,
            turn_id: TurnId::new(turn_id).map_err(|error| corrupt(error.to_string()))?,
        },
        StoredInputAttempt::Enqueue { queue_id } => InputAttempt::Enqueue { queue_id },
    };
    let attachments = stored
        .attachments
        .selections
        .into_iter()
        .map(InputAttachmentSelection::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(corrupt)?;
    let captured_attachments = decode_stored_input_attachments_v1(stored.attachments.captured)
        .map_err(|error| SqliteJournalError::Codec {
            detail: error.to_string(),
        })?;
    Ok(RecoveredInput {
        recovery_id,
        version: from_sqlite_u64(version, "recovered input version")?,
        input,
        attachments,
        captured_attachments,
        state,
        attempt,
        reason: stored.reason,
    })
}

impl From<&InputAttachmentSelection> for StoredFollowUpAttachmentV1 {
    fn from(value: &InputAttachmentSelection) -> Self {
        if let Some((blob, origin)) = value.fixed_image_source() {
            return Self::FixedImage(StoredFixedImageSelectionV1::FixedImage {
                path: value.as_str().to_owned(),
                blob: blob.into(),
                image_origin: origin.into(),
            });
        }
        if let Some((blob, range)) = value.material_source() {
            return Self::Material(StoredMaterialSelectionV1::Material {
                path: value.as_str().to_owned(),
                source_blob: blob.into(),
                byte_start: range.start,
                byte_end: range.end,
            });
        }
        match value.line_range() {
            Some(range) => Self::Lines(StoredFollowUpAttachmentLinesV1 {
                path: value.as_str().to_owned(),
                line_start: range.start(),
                line_end: range.end(),
                expected_sha256: value
                    .expected_digest()
                    .expect("ranged input selections carry their preview digest")
                    .to_lower_hex(),
            }),
            None => Self::WholeFile(value.as_str().to_owned()),
        }
    }
}

impl TryFrom<StoredFollowUpAttachmentV1> for InputAttachmentSelection {
    type Error = String;

    fn try_from(value: StoredFollowUpAttachmentV1) -> Result<Self, Self::Error> {
        match value {
            StoredFollowUpAttachmentV1::FixedImage(StoredFixedImageSelectionV1::FixedImage {
                path,
                blob,
                image_origin,
            }) => Self::fixed_image(
                InputAttachmentPath::new(path).map_err(|error| error.to_string())?,
                blob.decode().map_err(|error| error.to_string())?,
                image_origin.decode().map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string()),
            StoredFollowUpAttachmentV1::WholeFile(path) => {
                let path = InputAttachmentPath::new(path).map_err(|error| error.to_string())?;
                if path.is_material() {
                    return Err(
                        "material selection requires a source blob and byte range".to_owned()
                    );
                }
                Ok(Self::whole_file(path))
            }
            StoredFollowUpAttachmentV1::Material(StoredMaterialSelectionV1::Material {
                path,
                source_blob,
                byte_start,
                byte_end,
            }) => {
                let path = InputAttachmentPath::new(path).map_err(|error| error.to_string())?;
                let blob = source_blob.decode().map_err(|error| error.to_string())?;
                Self::material(path, blob, byte_start..byte_end).map_err(|error| error.to_string())
            }
            StoredFollowUpAttachmentV1::Lines(lines) => {
                let path =
                    InputAttachmentPath::new(lines.path).map_err(|error| error.to_string())?;
                if path.is_material() {
                    return Err("material selection cannot use a file line range".to_owned());
                }
                let range = InputAttachmentLineRange::new(lines.line_start, lines.line_end)
                    .ok_or_else(|| "invalid follow-up attachment line range".to_owned())?;
                let digest = Sha256Digest::from_lower_hex(&lines.expected_sha256)
                    .map_err(|error| error.to_string())?;
                Ok(Self::lines(path, range, digest))
            }
        }
    }
}

fn encode_follow_up_queue_payload(
    input: &str,
    selections: &[InputAttachmentSelection],
    captured_attachments: &[InputAttachment],
) -> Result<String, SqliteJournalError> {
    validate_input_selections(selections)?;
    if input.trim().is_empty() {
        return Err(SqliteJournalError::FollowUpQueueInputTooLarge { maximum: 0 });
    }
    if input.len() > codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES {
        return Err(SqliteJournalError::FollowUpQueueInputTooLarge {
            maximum: codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES,
        });
    }
    let captured = encode_stored_input_attachments_v1(captured_attachments).map_err(|error| {
        SqliteJournalError::Codec {
            detail: format!("follow-up queue captured attachment encoding failed: {error}"),
        }
    })?;
    let stored = StoredFollowUpQueueAttachmentsV1 {
        selections: selections
            .iter()
            .map(StoredFollowUpAttachmentV1::from)
            .collect(),
        captured,
    };
    let attachments_json =
        serde_json::to_string(&stored).map_err(|error| SqliteJournalError::Codec {
            detail: format!("follow-up queue attachment encoding failed: {error}"),
        })?;
    if input.len().saturating_add(attachments_json.len()) > MAX_FOLLOW_UP_QUEUE_CONTENT_BYTES {
        return Err(SqliteJournalError::FollowUpQueueContentTooLarge {
            maximum: MAX_FOLLOW_UP_QUEUE_CONTENT_BYTES,
        });
    }
    Ok(attachments_json)
}

fn validate_input_selections(
    selections: &[InputAttachmentSelection],
) -> Result<(), SqliteJournalError> {
    for selection in selections {
        if selection.path().is_material() != selection.material_source().is_some() {
            return Err(SqliteJournalError::Codec {
                detail: "material selections require their immutable source and byte range"
                    .to_owned(),
            });
        }
    }
    Ok(())
}

fn decode_follow_up_queue_attachments(
    attachments_json: &str,
) -> Result<(Vec<InputAttachmentSelection>, Vec<InputAttachment>), SqliteJournalError> {
    let stored = serde_json::from_str::<StoredFollowUpQueueAttachmentsV1>(attachments_json)
        .map_err(|error| SqliteJournalError::Codec {
            detail: format!("follow-up queue attachments are invalid: {error}"),
        })?;
    let selections = stored
        .selections
        .into_iter()
        .map(InputAttachmentSelection::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| SqliteJournalError::Codec {
            detail: format!("follow-up queue attachment selection is invalid: {error}"),
        })?;
    let captured = decode_stored_input_attachments_v1(stored.captured).map_err(|error| {
        SqliteJournalError::Codec {
            detail: format!("follow-up queue captured attachment is invalid: {error}"),
        }
    })?;
    Ok((selections, captured))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqliteCommitStage {
    BeforeCommit,
    AfterCommitBeforeAcknowledge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedMutationTransition {
    Applied,
    Finalized,
    Conflict(ManagedMutationConflictReason),
    RecoveryRequired(ManagedMutationRecoveryReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteDiagnostics {
    pub journal_mode: String,
    pub synchronous: i64,
    pub foreign_keys: bool,
    pub busy_timeout_ms: u64,
    pub database_schema_version: u32,
    pub sqlite_version: String,
    pub filesystem_assumption: &'static str,
}

/// A bounded preview of the first user input accepted locally by a Session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFirstRequestPreview {
    pub text: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCatalogEntry {
    session_id: SessionId,
    name: Option<String>,
    revision: Revision,
    cursor: EventSequence,
    lineage: Option<SessionLineage>,
    model: Option<String>,
    last_activity_milliseconds: Option<i64>,
    first_input_preview: Option<String>,
    progress: session_catalog::SessionProgress,
}

impl SessionCatalogEntry {
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// The user-assigned name, if this Session has one.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn cursor(&self) -> EventSequence {
        self.cursor
    }

    pub fn lineage(&self) -> Option<&SessionLineage> {
        self.lineage.as_ref()
    }

    /// The model saved in the Session descriptor, when one has been bound.
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Unix milliseconds of this Session's last execution event.
    /// Empty Sessions have no activity timestamp; settings changes do not
    /// create execution events.
    pub fn last_activity_milliseconds(&self) -> Option<i64> {
        self.last_activity_milliseconds
    }

    /// The first 240 characters of this Session's first local user input.
    /// Inherited history and attachment contents are not read for the catalog.
    pub fn first_input_preview(&self) -> Option<&str> {
        self.first_input_preview.as_deref()
    }

    /// The last local user request, excluding automatic Goal turns (240 characters).
    pub fn latest_input_preview(&self) -> Option<&str> {
        self.progress.latest_input.as_deref()
    }

    pub fn has_draft(&self) -> bool {
        self.progress.has_draft
    }

    pub fn queued_inputs(&self) -> usize {
        self.progress.queued
    }

    pub fn recovered_inputs(&self) -> usize {
        self.progress.recovered
    }

    pub fn last_event_kind(&self) -> Option<&str> {
        self.progress.last_event.as_deref()
    }

    /// Result of a local command or review when it settled at the catalog cursor.
    pub fn last_local_outcome(&self) -> Option<&str> {
        self.progress.local_outcome.as_deref()
    }
}

struct SessionCatalogRow {
    session_id: String,
    revision: Option<i64>,
    cursor: Option<i64>,
    parent_session_id: Option<String>,
    parent_checkpoint_id: Option<String>,
    descriptor_json: Option<String>,
    last_activity_milliseconds: Option<i64>,
    first_input_preview: Option<String>,
    name: Option<String>,
    latest_input: Option<String>,
    last_event: Option<String>,
    local_outcome: Option<String>,
    has_draft: bool,
    queued: i64,
    recovered: i64,
}

fn read_session_catalog_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionCatalogRow> {
    Ok(SessionCatalogRow {
        session_id: row.get(0)?,
        revision: row.get(1)?,
        cursor: row.get(2)?,
        parent_session_id: row.get(3)?,
        parent_checkpoint_id: row.get(4)?,
        descriptor_json: row.get(5)?,
        last_activity_milliseconds: row.get(6)?,
        first_input_preview: row.get(7)?,
        name: row.get(8)?,
        latest_input: row.get(9)?,
        last_event: row.get(10)?,
        local_outcome: row.get(11)?,
        has_draft: row.get(12)?,
        queued: row.get(13)?,
        recovered: row.get(14)?,
    })
}

fn decode_session_catalog_row(
    row: SessionCatalogRow,
) -> Result<SessionCatalogEntry, SqliteJournalError> {
    let session_id = SessionId::new(row.session_id).map_err(|error| corrupt(error.to_string()))?;
    let (revision, cursor) = match (row.revision, row.cursor) {
        (Some(revision), Some(cursor)) => (
            Revision(from_sqlite_u64(revision, "projection revision")?),
            EventSequence(from_sqlite_u64(cursor, "projection sequence")?),
        ),
        _ => {
            return Err(corrupt(format!(
                "Session {} has no runtime projection",
                session_id.as_str()
            )));
        }
    };
    if cursor.0 > 0 && row.last_activity_milliseconds.is_none() {
        return Err(corrupt(format!(
            "Session {} projection references missing event {}",
            session_id.as_str(),
            cursor.0
        )));
    }
    let model = row
        .descriptor_json
        .as_deref()
        .map(decode_descriptor)
        .transpose()
        .map_err(|detail| SqliteJournalError::Codec { detail })?
        .map(|descriptor| descriptor.provider_target().model().as_str().to_owned());
    let progress = session_catalog::SessionProgress {
        latest_input: row.latest_input,
        last_event: row.last_event,
        local_outcome: row.local_outcome,
        has_draft: row.has_draft,
        queued: usize_from_sqlite(row.queued, "queued inputs")?,
        recovered: usize_from_sqlite(row.recovered, "recovered inputs")?,
    };
    Ok(SessionCatalogEntry {
        progress,
        session_id,
        name: row.name,
        revision,
        cursor,
        lineage: decode_session_lineage(row.parent_session_id, row.parent_checkpoint_id)?,
        model,
        last_activity_milliseconds: row.last_activity_milliseconds,
        first_input_preview: row.first_input_preview,
    })
}

fn read_first_local_input(
    connection: &Connection,
    session_id: &SessionId,
    max_chars: i64,
) -> Result<Option<String>, SqliteJournalError> {
    connection
        .query_row(
            "SELECT (SELECT substr(json_extract(ledger.payload_json, '$.payload.input'), 1, ?2)
                     FROM runtime_commands AS command
                     CROSS JOIN semantic_ledger AS ledger
                       ON ledger.session_id = command.session_id
                      AND ledger.command_id = command.command_id
                     WHERE command.session_id = sessions.session_id
                       AND json_extract(ledger.payload_json, '$.kind') = 'UserInputAccepted'
                       AND NOT EXISTS (
                           SELECT 1 FROM semantic_ledger AS earlier
                           WHERE earlier.session_id = ledger.session_id
                             AND earlier.command_id = ledger.command_id
                             AND earlier.ordinal < ledger.ordinal
                             AND json_extract(earlier.payload_json, '$.kind') = 'UserInputAccepted')
                     ORDER BY command.next_revision
                     LIMIT 1)
             FROM runtime_sessions AS sessions
             WHERE sessions.session_id = ?1",
            params![session_id.as_str(), max_chars],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(map_sqlite)?
        .ok_or_else(|| SqliteJournalError::SessionNotFound {
            session_id: session_id.clone(),
        })
}

fn read_first_request_preview(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Option<SessionFirstRequestPreview>, SqliteJournalError> {
    const MAX_PREVIEW_CHARS: usize = 8192;

    Ok(
        read_first_local_input(connection, session_id, 8193)?.map(|mut text| {
            let truncated = if let Some((offset, _)) = text.char_indices().nth(MAX_PREVIEW_CHARS) {
                text.truncate(offset);
                true
            } else {
                false
            };
            SessionFirstRequestPreview { text, truncated }
        }),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DurableCounts {
    pub commands: u64,
    pub events: u64,
    pub ledger_entries: u64,
    pub projection_rows: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundProcessTaskState {
    Starting,
    Running,
    StopRequested,
    Exited,
    Cancelled,
    TimedOut,
    Failed,
    OutcomeUnknown,
}

impl BackgroundProcessTaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::StopRequested => "stop_requested",
            Self::Exited => "exited",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Failed => "failed",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }

    fn from_str(value: &str) -> Result<Self, SqliteJournalError> {
        match value {
            "starting" => Ok(Self::Starting),
            "running" => Ok(Self::Running),
            "stop_requested" => Ok(Self::StopRequested),
            "exited" => Ok(Self::Exited),
            "cancelled" => Ok(Self::Cancelled),
            "timed_out" => Ok(Self::TimedOut),
            "failed" => Ok(Self::Failed),
            "outcome_unknown" => Ok(Self::OutcomeUnknown),
            other => Err(SqliteJournalError::CorruptDatabase {
                detail: format!("unknown background process task state {other:?}"),
            }),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Exited | Self::Cancelled | Self::TimedOut | Self::Failed | Self::OutcomeUnknown
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundProcessTaskSpec {
    pub task_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub tool_call_id: String,
    pub effect_id: String,
    pub intent_digest: String,
    pub program: String,
    pub cwd: Option<String>,
    pub sandbox_level: String,
    pub filesystem_scope: String,
    pub network_scope: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundProcessTask {
    pub task_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub tool_call_id: String,
    pub effect_id: String,
    pub intent_digest: String,
    pub program: String,
    pub cwd: Option<String>,
    pub sandbox_level: String,
    pub filesystem_scope: String,
    pub network_scope: String,
    pub timeout_ms: u64,
    pub state: BackgroundProcessTaskState,
    pub ready: bool,
    pub terminal_json: Option<String>,
    pub created_at_milliseconds: i64,
    pub updated_at_milliseconds: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundResearchTaskState {
    Running,
    StopRequested,
    Completed,
    Cancelled,
    TimedOut,
    Failed,
    OutcomeUnknown,
}

impl BackgroundResearchTaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::StopRequested => "stop_requested",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Failed => "failed",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }

    fn from_str(value: &str) -> Result<Self, SqliteJournalError> {
        match value {
            "running" => Ok(Self::Running),
            "stop_requested" => Ok(Self::StopRequested),
            "completed" => Ok(Self::Completed),
            "cancelled" => Ok(Self::Cancelled),
            "timed_out" => Ok(Self::TimedOut),
            "failed" => Ok(Self::Failed),
            "outcome_unknown" => Ok(Self::OutcomeUnknown),
            other => Err(SqliteJournalError::CorruptDatabase {
                detail: format!("unknown background research task state {other:?}"),
            }),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed
                | Self::Cancelled
                | Self::TimedOut
                | Self::Failed
                | Self::OutcomeUnknown
        )
    }
}

pub const MAX_BACKGROUND_RESEARCH_TASKS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundResearchTaskSpec {
    pub task_id: String,
    pub child_session_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub tool_call_id: String,
    pub effect_id: String,
    pub intent_digest: String,
    pub objective: String,
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundResearchTask {
    pub task_id: String,
    pub child_session_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub tool_call_id: String,
    pub effect_id: String,
    pub intent_digest: String,
    pub objective: String,
    pub model: String,
    pub effort: Option<String>,
    pub state: BackgroundResearchTaskState,
    pub terminal_json: Option<String>,
    pub created_at_milliseconds: i64,
    pub updated_at_milliseconds: i64,
}

#[derive(Debug)]
pub enum SqliteJournalError {
    DatabaseAlreadyExists {
        path: PathBuf,
    },
    DatabaseNotFound {
        path: PathBuf,
    },
    Cas {
        detail: String,
    },
    CasStoreNotBound,
    CasStoreIdentityMismatch,
    ToolOutputNotFound {
        attempt_id: ModelAttemptId,
        effect_id: EffectId,
        stream: ToolOutputStream,
    },
    ToolOutputRangeOutOfBounds {
        offset: u64,
        addressable_bytes: u64,
    },
    ToolOutputPageTooLarge {
        requested: u32,
        maximum: u32,
    },
    ToolOutputPageSizeInvalid {
        requested: u32,
    },
    ToolOutputSensitive,
    ToolOutputReferenceInvalid {
        detail: String,
    },
    ToolImageReferenceInvalid {
        detail: String,
    },
    WebSourceNotFound {
        attempt_id: ModelAttemptId,
        effect_id: EffectId,
    },
    WebSourceRangeOutOfBounds {
        offset: u64,
        size_bytes: u64,
    },
    WebSourceInvalidByteOffset {
        offset: u64,
    },
    WebSourcePageSizeInvalid {
        requested: u32,
    },
    WebSourceReferenceInvalid {
        detail: String,
    },
    McpResultNotFound {
        attempt_id: ModelAttemptId,
        effect_id: EffectId,
    },
    McpResultRangeOutOfBounds {
        offset: u64,
        size_bytes: u64,
    },
    McpResultInvalidByteOffset {
        offset: u64,
    },
    McpResultPageSizeInvalid {
        requested: u32,
    },
    McpResultReferenceInvalid {
        detail: String,
    },
    ProviderOutputUnavailable {
        detail: String,
    },
    ProviderOutputPageSizeInvalid {
        requested: u32,
    },
    ProviderOutputRangeOutOfBounds {
        offset: u64,
        size_bytes: u64,
    },
    ProviderOutputInvalidByteOffset {
        offset: u64,
    },
    ResearchInvocationUnavailable {
        detail: String,
    },
    CodingInvocationUnavailable {
        detail: String,
    },
    CodingCheckOutputUnavailable {
        detail: String,
    },
    CodingCheckRecordUnavailable {
        detail: String,
    },
    CommittedTurnAnswerUnavailable {
        detail: String,
    },
    LocalShellResultHasReferences,
    MutationIdConflict {
        mutation_id: WorkspaceMutationId,
    },
    MutationEffectConflict {
        effect_id: EffectId,
    },
    MutationPrecondition {
        detail: String,
    },
    MutationStateCorrupt {
        detail: String,
    },
    MutationPrepareOutcomeUnknown {
        command_id: CommandId,
        mutation_id: WorkspaceMutationId,
        detail: String,
    },
    WorkspaceRootBindingMismatch,
    WorkspaceRootBindingRequired {
        workspace_id: codepursuit_protocol::WorkspaceId,
    },
    ManagedMutationRequiresPhaseApi,
    MutationPhaseOutcomeUnknown {
        command_id: CommandId,
        mutation_id: WorkspaceMutationId,
        detail: String,
    },
    UnsupportedDatabaseIdentity {
        observed: i32,
        supported: i32,
    },
    UnsupportedDatabaseSchema {
        observed: u32,
        supported: u32,
    },
    UnsupportedPublicDurableEventSchema {
        observed: SchemaVersion,
        supported: SchemaVersion,
    },
    UnsupportedCanonicalDigestInputVersion {
        observed: u16,
        supported: u16,
    },
    SessionAlreadyExists {
        session_id: SessionId,
    },
    SessionNotFound {
        session_id: SessionId,
    },
    SessionNameInvalid,
    SessionDeleteScopeStale,
    SessionDeleteHasUnresolvedWork {
        count: u64,
    },
    SessionDeletePending,
    SessionDeleteOperationMismatch,
    SessionDeleteCommitOutcomeUnknown {
        operation_id: String,
        detail: String,
    },
    SessionDescriptorMissing,
    SessionDescriptorConflict,
    ForkRequiresRecovery,
    ForkRequestInvalid,
    CheckpointNotStable,
    CheckpointRequiresWorkspace,
    CheckpointHasUnsettledMutation,
    CheckpointNotFound {
        checkpoint_id: CheckpointId,
    },
    CheckpointConflict {
        checkpoint_id: CheckpointId,
    },
    RevisionConflict {
        expected: Revision,
        current: Revision,
    },
    CommandIdConflict {
        command_id: CommandId,
    },
    FollowUpQueueFull {
        maximum: usize,
    },
    FollowUpQueueInputTooLarge {
        maximum: usize,
    },
    FollowUpQueueContentTooLarge {
        maximum: usize,
    },
    FollowUpQueueAttachmentBytesTooLarge {
        maximum: usize,
    },
    SessionInputDraftContentTooLarge {
        maximum: usize,
    },
    SessionInputDraftOutcomeUnknown {
        operation: &'static str,
        detail: String,
    },
    InputMaterialOutcomeUnknown {
        material_id: String,
        detail: String,
    },
    InputMaterialCapacity {
        maximum_items: usize,
        maximum_bytes: usize,
    },
    InputMaterialConflict {
        material_id: String,
    },
    InputMaterialInvalid {
        detail: String,
    },
    RecoveredInputCapacity {
        maximum: usize,
    },
    RecoveredInputContentTooLarge {
        maximum: usize,
    },
    InputVersionConflict {
        detail: String,
    },
    FollowUpQueueNotFound {
        queue_id: String,
    },
    FollowUpQueueStale {
        queue_id: String,
    },
    FollowUpQueueOutcomeUnknown {
        operation: &'static str,
        queue_id: Option<String>,
        detail: String,
    },
    BackgroundTaskCapacity {
        maximum: usize,
    },
    BackgroundTaskNotFound {
        task_id: String,
    },
    BackgroundTaskConflict {
        task_id: String,
        detail: String,
    },
    BackgroundTaskCommitOutcomeUnknown {
        task_id: String,
        detail: String,
    },
    BackgroundResearchTaskCapacity {
        maximum: usize,
    },
    BackgroundResearchTaskNotFound {
        task_id: String,
    },
    BackgroundResearchTaskConflict {
        task_id: String,
        detail: String,
    },
    BackgroundResearchTaskCommitOutcomeUnknown {
        task_id: String,
        detail: String,
    },
    BackgroundCodingTaskNotFound {
        task_id: String,
    },
    BackgroundCodingTaskConflict {
        task_id: String,
        detail: String,
    },
    BackgroundCodingTaskCommitOutcomeUnknown {
        task_id: String,
        detail: String,
    },
    BackgroundTaskOutputNotFound {
        task_id: String,
        stream: ToolOutputStream,
    },
    BackgroundTaskOutputUnavailable {
        task_id: String,
        stream: ToolOutputStream,
        detail: String,
    },
    ManagedMutationRequiresPrepareApi,
    EventWithoutTurn,
    NumericOutOfRange {
        field: &'static str,
    },
    SequenceExhausted,
    ClockBeforeUnixEpoch,
    Busy {
        detail: String,
    },
    CommitOutcomeUnknown {
        command_id: CommandId,
        detail: String,
    },
    CorruptDatabase {
        detail: String,
    },
    Codec {
        detail: String,
    },
    Sqlite {
        detail: String,
    },
    Replay(ReplayError),
}

impl fmt::Display for SqliteJournalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DatabaseAlreadyExists { path } => {
                write!(
                    formatter,
                    "SQLite Runtime database already exists: {}",
                    path.display()
                )
            }
            Self::DatabaseNotFound { path } => {
                write!(
                    formatter,
                    "SQLite Runtime database does not exist: {}",
                    path.display()
                )
            }
            Self::Cas { detail } => write!(formatter, "CAS operation failed: {detail}"),
            Self::CasStoreNotBound => write!(formatter, "CAS store is not bound to this journal"),
            Self::CasStoreIdentityMismatch => {
                write!(
                    formatter,
                    "CAS root identity does not match the SQLite store binding"
                )
            }
            Self::ToolOutputNotFound {
                attempt_id,
                effect_id,
                stream,
            } => write!(
                formatter,
                "no retained {stream:?} output is bound to attempt {} effect {} in this Session",
                attempt_id.as_str(),
                effect_id.as_str()
            ),
            Self::ToolOutputRangeOutOfBounds {
                offset,
                addressable_bytes,
            } => write!(
                formatter,
                "tool output offset {offset} is beyond the addressable {addressable_bytes}-byte output range"
            ),
            Self::ToolOutputPageTooLarge { requested, maximum } => write!(
                formatter,
                "tool output page requests {requested} bytes; maximum is {maximum}"
            ),
            Self::ToolOutputPageSizeInvalid { requested } => write!(
                formatter,
                "tool output page size {requested} bytes is invalid"
            ),
            Self::ToolOutputSensitive => {
                write!(
                    formatter,
                    "sensitive tool output is not available through this reader"
                )
            }
            Self::ToolOutputReferenceInvalid { detail } => {
                write!(formatter, "invalid tool output reference: {detail}")
            }
            Self::ToolImageReferenceInvalid { detail } => {
                write!(formatter, "invalid tool image reference: {detail}")
            }
            Self::ResearchInvocationUnavailable { detail } => {
                write!(formatter, "research invocation unavailable: {detail}")
            }
            Self::CodingInvocationUnavailable { detail } => {
                write!(formatter, "coding invocation unavailable: {detail}")
            }
            Self::CodingCheckOutputUnavailable { detail } => {
                write!(formatter, "coding check output unavailable: {detail}")
            }
            Self::CodingCheckRecordUnavailable { detail } => {
                write!(formatter, "coding check record unavailable: {detail}")
            }
            Self::CommittedTurnAnswerUnavailable { detail } => {
                write!(formatter, "committed turn answer unavailable: {detail}")
            }
            Self::WebSourceNotFound {
                attempt_id,
                effect_id,
            } => write!(
                formatter,
                "no retained web source is bound to attempt {} effect {} in this Session",
                attempt_id.as_str(),
                effect_id.as_str()
            ),
            Self::WebSourceRangeOutOfBounds { offset, size_bytes } => write!(
                formatter,
                "web source offset {offset} is beyond its {size_bytes}-byte text"
            ),
            Self::WebSourceInvalidByteOffset { offset } => write!(
                formatter,
                "web source offset {offset} is not a UTF-8 character boundary"
            ),
            Self::WebSourcePageSizeInvalid { requested } => write!(
                formatter,
                "web source page size {requested} must be between {MIN_WEB_SOURCE_READ_BYTES} and {MAX_WEB_SOURCE_READ_BYTES} bytes"
            ),
            Self::WebSourceReferenceInvalid { detail } => {
                write!(formatter, "invalid web source reference: {detail}")
            }
            Self::McpResultNotFound {
                attempt_id,
                effect_id,
            } => write!(
                formatter,
                "no retained MCP result is bound to attempt {} effect {} in this Session",
                attempt_id.as_str(),
                effect_id.as_str()
            ),
            Self::McpResultRangeOutOfBounds { offset, size_bytes } => write!(
                formatter,
                "MCP result offset {offset} is beyond its {size_bytes}-byte text"
            ),
            Self::McpResultInvalidByteOffset { offset } => write!(
                formatter,
                "MCP result offset {offset} is not a UTF-8 character boundary"
            ),
            Self::McpResultPageSizeInvalid { requested } => write!(
                formatter,
                "MCP result page size {requested} must be between {MIN_MCP_RESULT_READ_BYTES} and {MAX_MCP_RESULT_READ_BYTES} bytes"
            ),
            Self::McpResultReferenceInvalid { detail } => {
                write!(formatter, "invalid MCP result reference: {detail}")
            }
            Self::ProviderOutputUnavailable { detail } => {
                write!(formatter, "provider output unavailable: {detail}")
            }
            Self::ProviderOutputPageSizeInvalid { requested } => write!(
                formatter,
                "provider output page size {requested} must be between {MIN_PROVIDER_OUTPUT_READ_BYTES} and {MAX_PROVIDER_OUTPUT_READ_BYTES} bytes"
            ),
            Self::ProviderOutputRangeOutOfBounds { offset, size_bytes } => write!(
                formatter,
                "provider output offset {offset} is beyond its {size_bytes}-byte retained text"
            ),
            Self::ProviderOutputInvalidByteOffset { offset } => write!(
                formatter,
                "provider output offset {offset} is not a UTF-8 character boundary"
            ),
            Self::LocalShellResultHasReferences => {
                write!(
                    formatter,
                    "local shell results must contain inline text only"
                )
            }
            Self::MutationIdConflict { mutation_id } => write!(
                formatter,
                "managed mutation ID {} is already bound to different content",
                mutation_id.as_str()
            ),
            Self::MutationEffectConflict { effect_id } => write!(
                formatter,
                "effect {} is already bound to a different managed mutation",
                effect_id.as_str()
            ),
            Self::MutationPrecondition { detail } => {
                write!(formatter, "managed mutation precondition failed: {detail}")
            }
            Self::MutationStateCorrupt { detail } => {
                write!(
                    formatter,
                    "managed mutation durable state is inconsistent: {detail}"
                )
            }
            Self::MutationPrepareOutcomeUnknown {
                command_id,
                mutation_id,
                detail,
            } => write!(
                formatter,
                "managed mutation prepare outcome is unknown for command {} mutation {}: {detail}",
                command_id.as_str(),
                mutation_id.as_str()
            ),
            Self::WorkspaceRootBindingMismatch => {
                write!(
                    formatter,
                    "Workspace root identity does not match its durable binding"
                )
            }
            Self::WorkspaceRootBindingRequired { workspace_id } => write!(
                formatter,
                "Workspace {} has no durable root binding",
                workspace_id.as_str()
            ),
            Self::ManagedMutationRequiresPhaseApi => write!(
                formatter,
                "managed mutation lifecycle events require the dedicated phase transaction API"
            ),
            Self::MutationPhaseOutcomeUnknown {
                command_id,
                mutation_id,
                detail,
            } => write!(
                formatter,
                "managed mutation phase transaction {} for {} may have committed: {detail}; retry the exact identities",
                command_id.as_str(),
                mutation_id.as_str()
            ),
            Self::UnsupportedDatabaseIdentity {
                observed,
                supported,
            } => write!(
                formatter,
                "database application ID {observed} is not CodePursuit ID {supported}"
            ),
            Self::UnsupportedDatabaseSchema {
                observed,
                supported,
            } => write!(
                formatter,
                "unsupported SQLite schema {observed}. This build requires {supported}. Keep the original data and run codepursuit backup with the build that created it. Check the source and formats with --version."
            ),
            Self::UnsupportedPublicDurableEventSchema {
                observed,
                supported,
            } => write!(
                formatter,
                "unsupported Durable Event schema {}.{}. This build requires {}.{}. Keep the original data and run codepursuit backup with the build that created it. Check the source and formats with --version.",
                observed.major, observed.minor, supported.major, supported.minor
            ),
            Self::UnsupportedCanonicalDigestInputVersion {
                observed,
                supported,
            } => write!(
                formatter,
                "persisted canonical digest input version {observed} is unsupported; upgrade or migrate CodePursuit before opening it (supported {supported})"
            ),
            Self::SessionAlreadyExists { session_id } => {
                write!(formatter, "Session {} already exists", session_id.as_str())
            }
            Self::SessionNotFound { session_id } => {
                write!(formatter, "Session {} does not exist", session_id.as_str())
            }
            Self::SessionNameInvalid => write!(
                formatter,
                "Session name must be nonempty, single-line, contain no control characters, and be at most 200 Unicode characters"
            ),
            Self::SessionDeleteScopeStale => write!(
                formatter,
                "Session deletion preview is stale; preview the selected scope again"
            ),
            Self::SessionDeleteHasUnresolvedWork { count } => write!(
                formatter,
                "Session deletion scope contains {count} unresolved records; review the preview and explicitly discard them to continue"
            ),
            Self::SessionDeletePending => write!(
                formatter,
                "a Session deletion cleanup is pending; retry it before starting another deletion"
            ),
            Self::SessionDeleteOperationMismatch => write!(
                formatter,
                "pending Session deletion operation does not match the requested operation"
            ),
            Self::SessionDeleteCommitOutcomeUnknown {
                operation_id,
                detail,
            } => write!(
                formatter,
                "Session deletion commit outcome is unknown for operation {operation_id}; inspect or retry the pending cleanup: {detail}"
            ),
            Self::SessionDescriptorMissing => write!(formatter, "Session descriptor is not bound"),
            Self::SessionDescriptorConflict => {
                write!(
                    formatter,
                    "Session descriptor is already bound to different content"
                )
            }
            Self::ForkRequiresRecovery => {
                write!(formatter, "recover the current Session before forking it")
            }
            Self::ForkRequestInvalid => {
                write!(
                    formatter,
                    "the selected request is not a user Turn start in this Session"
                )
            }
            Self::CheckpointNotStable => {
                write!(formatter, "checkpoint requires a terminal or empty Session")
            }
            Self::CheckpointRequiresWorkspace => {
                write!(
                    formatter,
                    "checkpoint requires at least one Workspace binding"
                )
            }
            Self::CheckpointHasUnsettledMutation => {
                write!(
                    formatter,
                    "checkpoint requires all managed mutations to be finalized"
                )
            }
            Self::CheckpointNotFound { checkpoint_id } => write!(
                formatter,
                "checkpoint {} does not exist",
                checkpoint_id.as_str()
            ),
            Self::CheckpointConflict { checkpoint_id } => write!(
                formatter,
                "checkpoint {} is already bound to different state",
                checkpoint_id.as_str()
            ),
            Self::RevisionConflict { expected, current } => write!(
                formatter,
                "SQLite journal revision conflict: expected {}, current {}",
                expected.0, current.0
            ),
            Self::CommandIdConflict { command_id } => write!(
                formatter,
                "command ID {} was already committed with different content",
                command_id.as_str()
            ),
            Self::FollowUpQueueFull { maximum } => write!(
                formatter,
                "the durable follow-up queue is full ({maximum} items); send, recall, or clear an existing item first"
            ),
            Self::FollowUpQueueInputTooLarge { maximum } => write!(
                formatter,
                "queued input exceeds the {maximum}-byte input limit"
            ),
            Self::FollowUpQueueContentTooLarge { maximum } => write!(
                formatter,
                "queued input metadata exceeds the {maximum}-byte durable bound"
            ),
            Self::FollowUpQueueAttachmentBytesTooLarge { maximum } => write!(
                formatter,
                "queued attachment content exceeds the {maximum}-byte durable bound"
            ),
            Self::SessionInputDraftContentTooLarge { maximum } => write!(
                formatter,
                "Session input draft exceeds the {maximum}-byte durable bound"
            ),
            Self::SessionInputDraftOutcomeUnknown { operation, detail } => write!(
                formatter,
                "Session input draft {operation} outcome is unknown; reopen the Session and inspect its saved input: {detail}"
            ),
            Self::InputMaterialOutcomeUnknown {
                material_id,
                detail,
            } => write!(
                formatter,
                "input material {material_id} commit outcome is unknown; query the same identity: {detail}"
            ),
            Self::InputMaterialCapacity {
                maximum_items,
                maximum_bytes,
            } => write!(
                formatter,
                "the input material collection is limited to {maximum_items} items and {maximum_bytes} bytes"
            ),
            Self::InputMaterialConflict { material_id } => write!(
                formatter,
                "input material {material_id} already refers to different content"
            ),
            Self::InputMaterialInvalid { detail } => {
                write!(formatter, "invalid input material: {detail}")
            }
            Self::RecoveredInputCapacity { maximum } => write!(
                formatter,
                "the recovery collection is full ({maximum} items)"
            ),
            Self::RecoveredInputContentTooLarge { maximum } => write!(
                formatter,
                "recovered input exceeds the {maximum}-byte durable bound"
            ),
            Self::InputVersionConflict { detail } => {
                write!(formatter, "input version conflict: {detail}")
            }
            Self::FollowUpQueueNotFound { queue_id } => write!(
                formatter,
                "durable follow-up queue item {queue_id} does not exist"
            ),
            Self::FollowUpQueueStale { queue_id } => write!(
                formatter,
                "durable follow-up queue item {queue_id} is no longer the queue head"
            ),
            Self::FollowUpQueueOutcomeUnknown {
                operation,
                queue_id,
                detail,
            } => write!(
                formatter,
                "durable follow-up queue {operation} outcome is unknown{}: {detail}",
                queue_id
                    .as_deref()
                    .map(|id| format!(" for item {id}"))
                    .unwrap_or_default()
            ),
            Self::ManagedMutationRequiresPrepareApi => write!(
                formatter,
                "WorkspaceMutationPrepared must be committed through prepare_managed_mutation"
            ),
            Self::EventWithoutTurn => write!(formatter, "recovery event has no turn identity"),
            Self::NumericOutOfRange { field } => {
                write!(formatter, "{field} cannot be represented by SQLite INTEGER")
            }
            Self::SequenceExhausted => write!(formatter, "journal event sequence is exhausted"),
            Self::ClockBeforeUnixEpoch => {
                write!(formatter, "system clock is before the Unix epoch")
            }
            Self::Busy { detail } => write!(formatter, "SQLite Runtime database is busy: {detail}"),
            Self::CommitOutcomeUnknown { command_id, detail } => write!(
                formatter,
                "SQLite commit outcome for command {} is unknown; reopen and query the same command identity: {detail}",
                command_id.as_str()
            ),
            Self::CorruptDatabase { detail } => {
                write!(
                    formatter,
                    "SQLite Runtime database is inconsistent: {detail}"
                )
            }
            Self::BackgroundTaskCapacity { maximum } => write!(
                formatter,
                "background process task capacity is full ({maximum})"
            ),
            Self::BackgroundTaskNotFound { task_id } => {
                write!(
                    formatter,
                    "background process task {task_id} does not exist"
                )
            }
            Self::BackgroundTaskConflict { task_id, detail } => write!(
                formatter,
                "background process task {task_id} conflicts with durable state: {detail}"
            ),
            Self::BackgroundTaskCommitOutcomeUnknown { task_id, detail } => write!(
                formatter,
                "background process task {task_id} commit outcome is unknown; reopen and inspect the task: {detail}"
            ),
            Self::BackgroundResearchTaskCapacity { maximum } => write!(
                formatter,
                "background research task capacity is full ({maximum})"
            ),
            Self::BackgroundResearchTaskNotFound { task_id } => write!(
                formatter,
                "background research task {task_id} does not exist"
            ),
            Self::BackgroundResearchTaskConflict { task_id, detail } => write!(
                formatter,
                "background research task {task_id} conflicts with durable state: {detail}"
            ),
            Self::BackgroundResearchTaskCommitOutcomeUnknown { task_id, detail } => write!(
                formatter,
                "background research task {task_id} commit outcome is unknown; reopen and inspect the task: {detail}"
            ),
            Self::BackgroundCodingTaskNotFound { task_id } => write!(
                formatter,
                "background coding task or root {task_id} does not exist"
            ),
            Self::BackgroundCodingTaskConflict { task_id, detail } => write!(
                formatter,
                "background coding task {task_id} conflicts with durable state: {detail}"
            ),
            Self::BackgroundCodingTaskCommitOutcomeUnknown { task_id, detail } => write!(
                formatter,
                "background coding task {task_id} commit outcome is unknown; inspect its durable facts: {detail}"
            ),
            Self::BackgroundTaskOutputNotFound { task_id, stream } => write!(
                formatter,
                "no retained {stream:?} output is bound to background process task {task_id}"
            ),
            Self::BackgroundTaskOutputUnavailable {
                task_id,
                stream,
                detail,
            } => write!(
                formatter,
                "retained {stream:?} output for background process task {task_id} is unavailable: {detail}"
            ),
            Self::Codec { detail } => write!(formatter, "recovery codec rejected data: {detail}"),
            Self::Sqlite { detail } => write!(formatter, "SQLite Runtime journal failed: {detail}"),
            Self::Replay(error) => {
                write!(formatter, "Runtime replay rejected SQLite data: {error}")
            }
        }
    }
}

impl Error for SqliteJournalError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Replay(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ReplayError> for SqliteJournalError {
    fn from(error: ReplayError) -> Self {
        Self::Replay(error)
    }
}

impl From<CasError> for SqliteJournalError {
    fn from(error: CasError) -> Self {
        Self::Cas {
            detail: error.to_string(),
        }
    }
}

type CommitObserver = Box<dyn FnMut(SqliteCommitStage)>;

#[derive(Debug)]
struct CasAttachmentReader {
    root_path: PathBuf,
    database_id: String,
    store_id: String,
}

impl ContextAttachmentReader for CasAttachmentReader {
    fn read(&self, reference: &CasBlobReferenceV1) -> Result<Vec<u8>, String> {
        let store =
            CasStore::create_or_open(&self.root_path, &self.database_id, Some(&self.store_id))
                .map_err(|error| error.to_string())?;
        let bytes = store
            .read_reference(reference)
            .map_err(|error| error.to_string())?;
        store
            .revalidate_namespace()
            .map_err(|error| error.to_string())?;
        Ok(bytes)
    }
}

/// A cloneable, thread-safe handle for retained tool-output CAS operations.
///
/// It deliberately carries paths and immutable store identity instead of a
/// SQLite connection. Worker threads can publish/read through the handle while
/// the owner keeps using its journal connection.
#[derive(Clone)]
pub struct ToolOutputStore {
    database_path: PathBuf,
    root_path: PathBuf,
    database_id: String,
    store_id: String,
    session_id: SessionId,
    ancestor_event_sequences: Vec<(SessionId, EventSequence)>,
    web_source_cache: Arc<web_source::WebSourceCache>,
    mcp_result_cache: Arc<mcp_result::McpResultCache>,
}

impl fmt::Debug for ToolOutputStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolOutputStore")
            .field("database_path", &self.database_path)
            .field("root_path", &self.root_path)
            .field("session_id", &self.session_id)
            .field("database_id", &"<bound>")
            .field("store_id", &"<bound>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ToolOutputPage {
    pub bytes: Vec<u8>,
    pub offset: u64,
    pub stored_bytes: u64,
    pub head_bytes: u64,
    pub unavailable_bytes: u64,
    pub next_offset: Option<u64>,
}

impl fmt::Debug for ToolOutputPage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolOutputPage")
            .field("offset", &self.offset)
            .field("stored_bytes", &self.stored_bytes)
            .field("head_bytes", &self.head_bytes)
            .field("unavailable_bytes", &self.unavailable_bytes)
            .field("next_offset", &self.next_offset)
            .field("bytes", &"<redacted>")
            .finish()
    }
}

/// Build a page for an owner-local background process's bounded head/tail capture.
///
/// Offsets use the original stream coordinates. `stored_bytes` remains the total
/// retained head and tail length; the omitted interval lies between them. Live
/// EOF pages keep `next_offset` set so callers can poll the same cursor again.
pub fn page_retained_background_output(
    head: &[u8],
    tail: &[u8],
    unavailable_bytes: u64,
    offset: u64,
    max_bytes: u32,
    live: bool,
) -> Result<ToolOutputPage, SqliteJournalError> {
    if max_bytes == 0 {
        return Err(SqliteJournalError::ToolOutputPageSizeInvalid { requested: 0 });
    }
    if max_bytes > MAX_TOOL_OUTPUT_PAGE_BYTES {
        return Err(SqliteJournalError::ToolOutputPageTooLarge {
            requested: max_bytes,
            maximum: MAX_TOOL_OUTPUT_PAGE_BYTES,
        });
    }

    let head_bytes =
        u64::try_from(head.len()).map_err(|_| SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "background task output head size is outside the bounded contract".to_owned(),
        })?;
    let tail_bytes =
        u64::try_from(tail.len()).map_err(|_| SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "background task output tail size is outside the bounded contract".to_owned(),
        })?;
    let stored_bytes = head_bytes.checked_add(tail_bytes).ok_or_else(|| {
        SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "background task retained output size overflowed".to_owned(),
        }
    })?;
    let total_bytes = stored_bytes.checked_add(unavailable_bytes).ok_or_else(|| {
        SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "background task output size overflowed".to_owned(),
        }
    })?;
    let tail_start = head_bytes.checked_add(unavailable_bytes).ok_or_else(|| {
        SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "background task output tail position overflowed".to_owned(),
        }
    })?;
    if offset > total_bytes {
        return Err(SqliteJournalError::ToolOutputRangeOutOfBounds {
            offset,
            addressable_bytes: total_bytes,
        });
    }

    let max = u64::from(max_bytes);
    let (bytes, next_offset) = if offset < head_bytes {
        let end = offset.saturating_add(max).min(head_bytes);
        let mut bytes = head[offset as usize..end as usize].to_vec();
        let mut end_offset = end;
        if unavailable_bytes == 0 && end_offset == head_bytes && bytes.len() < max_bytes as usize {
            let consumed = end_offset.saturating_sub(offset);
            let tail_end = max.saturating_sub(consumed).min(tail_bytes);
            bytes.extend_from_slice(&tail[..tail_end as usize]);
            end_offset = head_bytes + tail_end;
        }
        let next_offset = if unavailable_bytes > 0 && end_offset == head_bytes {
            Some(tail_start)
        } else if end_offset < total_bytes {
            Some(end_offset)
        } else if live {
            Some(total_bytes)
        } else {
            None
        };
        (bytes, next_offset)
    } else if unavailable_bytes > 0 && offset < tail_start {
        // The cursor is in the omitted interval. Do not map it into the
        // compacted head+tail buffer; point directly to the retained tail.
        (Vec::new(), Some(tail_start))
    } else {
        let tail_offset = offset.saturating_sub(tail_start);
        let tail_end = tail_offset.saturating_add(max).min(tail_bytes);
        let bytes = tail[tail_offset as usize..tail_end as usize].to_vec();
        let end_offset = tail_start + tail_end;
        let next_offset = if end_offset < total_bytes {
            Some(end_offset)
        } else if live {
            Some(total_bytes)
        } else {
            None
        };
        (bytes, next_offset)
    };

    Ok(ToolOutputPage {
        bytes,
        offset,
        stored_bytes,
        head_bytes,
        unavailable_bytes,
        next_offset,
    })
}

struct ToolOutputRow {
    digest_algorithm: String,
    digest: String,
    stored_bytes: i64,
    head_bytes: i64,
    unavailable_bytes: i64,
    sensitivity: String,
}

fn query_tool_output_row(
    connection: &Connection,
    session_id: &SessionId,
    attempt_id: &ModelAttemptId,
    effect_id: &EffectId,
    stream: ToolOutputStream,
    max_event_sequence: Option<u64>,
) -> Result<Option<(ToolOutputRow, i64)>, SqliteJournalError> {
    let row = |row: &rusqlite::Row<'_>| {
        Ok((
            ToolOutputRow {
                digest_algorithm: row.get(0)?,
                digest: row.get(1)?,
                stored_bytes: row.get(2)?,
                head_bytes: row.get(3)?,
                unavailable_bytes: row.get(4)?,
                sensitivity: row.get(5)?,
            },
            row.get(6)?,
        ))
    };
    let max_event_sequence = max_event_sequence
        .map(|value| to_sqlite_u64(value, "tool output checkpoint event sequence"))
        .transpose()?;
    connection
        .query_row(
            "SELECT digest_algorithm, digest, size_bytes, head_bytes,
                    unavailable_bytes, sensitivity, recorded_event_sequence
             FROM tool_output_artifacts
             WHERE session_id = ?1 AND attempt_id = ?2 AND effect_id = ?3 AND stream = ?4
               AND (?5 IS NULL OR recorded_event_sequence <= ?5)",
            params![
                session_id.as_str(),
                attempt_id.as_str(),
                effect_id.as_str(),
                stream.as_str(),
                max_event_sequence,
            ],
            row,
        )
        .optional()
        .map_err(map_sqlite)
}

fn validate_tool_output_page_size(max_bytes: u32) -> Result<(), SqliteJournalError> {
    if max_bytes == 0 {
        return Err(SqliteJournalError::ToolOutputPageSizeInvalid { requested: 0 });
    }
    if max_bytes > MAX_TOOL_OUTPUT_PAGE_BYTES {
        return Err(SqliteJournalError::ToolOutputPageTooLarge {
            requested: max_bytes,
            maximum: MAX_TOOL_OUTPUT_PAGE_BYTES,
        });
    }
    Ok(())
}

fn page_tool_output_row(
    row: ToolOutputRow,
    offset: u64,
    max_bytes: u32,
    open_store: impl FnOnce() -> Result<CasStore, SqliteJournalError>,
) -> Result<ToolOutputPage, SqliteJournalError> {
    if row.sensitivity == "sensitive" {
        return Err(SqliteJournalError::ToolOutputSensitive);
    }
    if row.sensitivity != "public" && row.sensitivity != "workspace" {
        return Err(SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "unknown tool output sensitivity".to_owned(),
        });
    }

    if row.digest_algorithm != crate::CAS_DIGEST_ALGORITHM_V1 {
        return Err(SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "unsupported tool output digest algorithm".to_owned(),
        });
    }
    let digest = Sha256Digest::from_lower_hex(&row.digest).map_err(|_| {
        SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "tool output digest is not lowercase SHA-256".to_owned(),
        }
    })?;
    let stored_bytes = from_sqlite_u64(row.stored_bytes, "tool output size")?;
    let head_bytes = from_sqlite_u64(row.head_bytes, "tool output head size")?;
    let unavailable_bytes = from_sqlite_u64(row.unavailable_bytes, "tool output unavailable size")?;
    if stored_bytes == 0
        || stored_bytes > u64::try_from(MAX_TOOL_OUTPUT_ARTIFACT_BYTES).unwrap()
        || head_bytes > stored_bytes
    {
        return Err(SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "tool output size metadata is outside the bounded contract".to_owned(),
        });
    }
    if offset > stored_bytes {
        return Err(SqliteJournalError::ToolOutputRangeOutOfBounds {
            offset,
            addressable_bytes: stored_bytes,
        });
    }
    let cas_reference = CasBlobReferenceV1::new(
        digest,
        stored_bytes,
        "text/plain",
        CasSensitivity::Workspace,
    )
    .map_err(|error| SqliteJournalError::ToolOutputReferenceInvalid {
        detail: error.to_string(),
    })?;
    let store = open_store()?;
    let bytes = store.read_reference(&cas_reference)?;
    store.revalidate_namespace()?;
    let end_offset = (offset + u64::from(max_bytes)).min(stored_bytes);
    let start = offset as usize;
    let end = end_offset as usize;
    Ok(ToolOutputPage {
        bytes: bytes[start..end].to_vec(),
        offset,
        stored_bytes,
        head_bytes,
        unavailable_bytes,
        next_offset: (end_offset < stored_bytes).then_some(end_offset),
    })
}

impl ToolOutputStore {
    /// Publish a bounded image as an Attachment in this handle's bound CAS.
    /// The returned reference is not owned by the journal until the caller
    /// commits it with the effect result.
    pub fn publish_image(
        &self,
        bytes: &[u8],
        media_type: &str,
        sensitivity: ToolResultSensitivity,
    ) -> Result<CasBlobReferenceV1, SqliteJournalError> {
        if bytes.is_empty() || bytes.len() > MAX_TOOL_IMAGE_BYTES {
            return Err(SqliteJournalError::ToolImageReferenceInvalid {
                detail: format!("image size must be between 1 and {MAX_TOOL_IMAGE_BYTES} bytes"),
            });
        }
        if !matches!(media_type, "image/png" | "image/jpeg" | "image/webp") {
            return Err(SqliteJournalError::ToolImageReferenceInvalid {
                detail: "MIME type must be PNG, JPEG, or WebP".to_owned(),
            });
        }
        let cas_sensitivity = match sensitivity {
            ToolResultSensitivity::Public | ToolResultSensitivity::Workspace => {
                CasSensitivity::Workspace
            }
            ToolResultSensitivity::Sensitive => CasSensitivity::Sensitive,
        };
        let input = MutationBlobInput::new(bytes.to_vec(), media_type, cas_sensitivity).map_err(
            |error| SqliteJournalError::ToolImageReferenceInvalid {
                detail: error.to_string(),
            },
        )?;
        let store =
            CasStore::create_or_open(&self.root_path, &self.database_id, Some(&self.store_id))?;
        let reference = store.publish(BlobRole::Attachment, &input, &mut |_| {})?;
        store.revalidate_namespace()?;
        Ok(reference)
    }

    pub fn publish(
        &self,
        stream: ToolOutputStream,
        bytes: &[u8],
        head_bytes: u64,
        unavailable_bytes: u64,
    ) -> Result<ToolOutputReference, SqliteJournalError> {
        let stored_bytes = u64::try_from(bytes.len()).map_err(|_| {
            SqliteJournalError::ToolOutputReferenceInvalid {
                detail: "tool output size is outside the bounded contract".to_owned(),
            }
        })?;
        if bytes.is_empty() {
            return Err(SqliteJournalError::ToolOutputReferenceInvalid {
                detail: "tool output artifact must not be empty".to_owned(),
            });
        }
        if bytes.len() > MAX_TOOL_OUTPUT_ARTIFACT_BYTES {
            return Err(SqliteJournalError::ToolOutputReferenceInvalid {
                detail: "tool output artifact exceeds the 512 KiB per-stream limit".to_owned(),
            });
        }
        if head_bytes > stored_bytes {
            return Err(SqliteJournalError::ToolOutputReferenceInvalid {
                detail: "tool output head exceeds retained artifact bytes".to_owned(),
            });
        }
        let store =
            CasStore::create_or_open(&self.root_path, &self.database_id, Some(&self.store_id))?;
        let mutation_input =
            MutationBlobInput::new(bytes.to_vec(), "text/plain", CasSensitivity::Workspace)
                .map_err(|error| SqliteJournalError::ToolOutputReferenceInvalid {
                    detail: error.to_string(),
                })?;
        let reference = store.publish(BlobRole::ToolOutput, &mutation_input, &mut |_| {})?;
        store.revalidate_namespace()?;
        Ok(ToolOutputReference {
            stream,
            digest: reference.digest().to_lower_hex(),
            stored_bytes: reference.size_bytes(),
            head_bytes,
            unavailable_bytes,
        })
    }

    pub fn read(
        &self,
        attempt_id: &ModelAttemptId,
        effect_id: &EffectId,
        stream: ToolOutputStream,
        offset: u64,
        max_bytes: u32,
    ) -> Result<ToolOutputPage, SqliteJournalError> {
        validate_tool_output_page_size(max_bytes)?;
        let connection =
            Connection::open_with_flags(&self.database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(map_sqlite)?;
        configure_busy_timeout(&connection)?;
        let mut row = query_tool_output_row(
            &connection,
            &self.session_id,
            attempt_id,
            effect_id,
            stream,
            None,
        )?;
        for (session_id, event_sequence) in &self.ancestor_event_sequences {
            if row.is_some() {
                break;
            }
            row = query_tool_output_row(
                &connection,
                session_id,
                attempt_id,
                effect_id,
                stream,
                Some(event_sequence.0),
            )?;
        }
        let (row, _) = row.ok_or_else(|| SqliteJournalError::ToolOutputNotFound {
            effect_id: effect_id.clone(),
            attempt_id: attempt_id.clone(),
            stream,
        })?;

        page_tool_output_row(row, offset, max_bytes, || {
            CasStore::create_or_open(&self.root_path, &self.database_id, Some(&self.store_id))
                .map_err(Into::into)
        })
    }

    pub fn read_background(
        &self,
        task_id: &str,
        stream: ToolOutputStream,
        offset: u64,
        max_bytes: u32,
    ) -> Result<ToolOutputPage, SqliteJournalError> {
        if max_bytes == 0 {
            return Err(SqliteJournalError::ToolOutputPageSizeInvalid { requested: 0 });
        }
        if max_bytes > MAX_TOOL_OUTPUT_PAGE_BYTES {
            return Err(SqliteJournalError::ToolOutputPageTooLarge {
                requested: max_bytes,
                maximum: MAX_TOOL_OUTPUT_PAGE_BYTES,
            });
        }
        let connection =
            Connection::open_with_flags(&self.database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(map_sqlite)?;
        configure_busy_timeout(&connection)?;

        let task: Option<(String, Option<String>)> = connection
            .query_row(
                "SELECT state, terminal_json
                 FROM background_process_tasks
                 WHERE session_id = ?1 AND task_id = ?2",
                params![self.session_id.as_str(), task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        let Some((task_state, terminal_json)) = task else {
            return Err(SqliteJournalError::BackgroundTaskNotFound {
                task_id: task_id.to_owned(),
            });
        };

        let row = connection
            .query_row(
                "SELECT digest_algorithm, digest, size_bytes, head_bytes,
                        unavailable_bytes, sensitivity
                 FROM background_process_task_output
                 WHERE session_id = ?1 AND task_id = ?2 AND stream = ?3",
                params![self.session_id.as_str(), task_id, stream.as_str()],
                |row| {
                    Ok(ToolOutputRow {
                        digest_algorithm: row.get(0)?,
                        digest: row.get(1)?,
                        stored_bytes: row.get(2)?,
                        head_bytes: row.get(3)?,
                        unavailable_bytes: row.get(4)?,
                        sensitivity: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(map_sqlite)?;

        let Some(row) = row else {
            let metadata = terminal_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok());
            if task_state == "outcome_unknown" {
                return Err(SqliteJournalError::BackgroundTaskOutputUnavailable {
                    task_id: task_id.to_owned(),
                    stream,
                    detail: "task outcome is unresolved; retained output cannot be confirmed"
                        .to_owned(),
                });
            }
            let stream_name = stream.as_str();
            let unavailable = metadata
                .as_ref()
                .and_then(|value| value.get("output_unavailable"))
                .and_then(serde_json::Value::as_array)
                .is_some_and(|values| {
                    values
                        .iter()
                        .any(|value| value.as_str() == Some(stream_name))
                });
            if unavailable {
                return Err(SqliteJournalError::BackgroundTaskOutputUnavailable {
                    task_id: task_id.to_owned(),
                    stream,
                    detail: "CAS publication failed for this stream".to_owned(),
                });
            }
            let prefix = match stream {
                ToolOutputStream::Stdout => "stdout",
                ToolOutputStream::Stderr => "stderr",
            };
            let retained_bytes = metadata
                .as_ref()
                .and_then(|value| {
                    value
                        .get(format!("{prefix}_retained_bytes"))
                        .and_then(serde_json::Value::as_u64)
                })
                .unwrap_or(0);
            let omitted_bytes = metadata
                .as_ref()
                .and_then(|value| {
                    value
                        .get(format!("{prefix}_omitted_bytes"))
                        .and_then(serde_json::Value::as_u64)
                })
                .unwrap_or(0);
            if retained_bytes > 0 || omitted_bytes > 0 {
                return Err(SqliteJournalError::BackgroundTaskOutputUnavailable {
                    task_id: task_id.to_owned(),
                    stream,
                    detail: "retained output metadata exists but its CAS reference is missing"
                        .to_owned(),
                });
            }
            if offset > 0 {
                return Err(SqliteJournalError::ToolOutputRangeOutOfBounds {
                    offset,
                    addressable_bytes: 0,
                });
            }
            let _ = task_state;
            return Ok(ToolOutputPage {
                bytes: Vec::new(),
                offset: 0,
                stored_bytes: 0,
                head_bytes: 0,
                unavailable_bytes: 0,
                next_offset: None,
            });
        };

        if row.sensitivity == "sensitive"
            || (row.sensitivity != "public" && row.sensitivity != "workspace")
        {
            return Err(SqliteJournalError::ToolOutputSensitive);
        }
        if row.digest_algorithm != crate::CAS_DIGEST_ALGORITHM_V1 {
            return Err(SqliteJournalError::ToolOutputReferenceInvalid {
                detail: "unsupported background task output digest algorithm".to_owned(),
            });
        }
        let digest = Sha256Digest::from_lower_hex(&row.digest).map_err(|_| {
            SqliteJournalError::ToolOutputReferenceInvalid {
                detail: "background task output digest is not lowercase SHA-256".to_owned(),
            }
        })?;
        let stored_bytes = from_sqlite_u64(row.stored_bytes, "background task output size")?;
        let head_bytes = from_sqlite_u64(row.head_bytes, "background task output head size")?;
        let unavailable_bytes = from_sqlite_u64(
            row.unavailable_bytes,
            "background task output unavailable size",
        )?;
        if stored_bytes == 0
            || stored_bytes > u64::try_from(MAX_TOOL_OUTPUT_ARTIFACT_BYTES).unwrap()
            || head_bytes > stored_bytes
        {
            return Err(SqliteJournalError::ToolOutputReferenceInvalid {
                detail: "background task output metadata is outside the bounded contract"
                    .to_owned(),
            });
        }
        let total_bytes = stored_bytes.checked_add(unavailable_bytes).ok_or_else(|| {
            SqliteJournalError::ToolOutputReferenceInvalid {
                detail: "background task output size overflowed".to_owned(),
            }
        })?;
        if offset > total_bytes {
            return Err(SqliteJournalError::ToolOutputRangeOutOfBounds {
                offset,
                addressable_bytes: total_bytes,
            });
        }
        let reference = CasBlobReferenceV1::new(
            digest,
            stored_bytes,
            "text/plain",
            CasSensitivity::Workspace,
        )
        .map_err(|error| SqliteJournalError::ToolOutputReferenceInvalid {
            detail: error.to_string(),
        })?;
        let store =
            CasStore::create_or_open(&self.root_path, &self.database_id, Some(&self.store_id))?;
        let bytes = store.read_reference(&reference)?;
        store.revalidate_namespace()?;
        let head_len = usize::try_from(head_bytes).map_err(|_| {
            SqliteJournalError::ToolOutputReferenceInvalid {
                detail: "background task output head size is outside the bounded contract"
                    .to_owned(),
            }
        })?;
        page_retained_background_output(
            &bytes[..head_len],
            &bytes[head_len..],
            unavailable_bytes,
            offset,
            max_bytes,
            false,
        )
    }
}

pub struct SqliteRuntimeJournal {
    connection: Connection,
    session_id: SessionId,
    initial: SessionState,
    projection: SessionState,
    records: Vec<ExecutionTransaction>,
    ledger: EffectiveLedger,
    descriptor: Option<SessionDescriptor>,
    lineage: Option<SessionLineage>,
    last_event_sequence: EventSequence,
    commit_observer: Option<CommitObserver>,
}

fn sqlite_sidecar_path(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

// SQLite may consume an existing journal even when the main file is new.
// A dangling link also reserves its directory entry.
fn require_absent_sidecars(database: &Path) -> Result<(), SqliteJournalError> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let path = sqlite_sidecar_path(database, suffix);
        match path.symlink_metadata() {
            Ok(_) => return Err(SqliteJournalError::DatabaseAlreadyExists { path }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(map_io(error)),
        }
    }
    Ok(())
}

fn cleanup_failed_database(
    path: &Path,
    created: &File,
    empty_only: bool,
    cause: SqliteJournalError,
) -> SqliteJournalError {
    let cleanup = || -> io::Result<()> {
        let original = created.metadata()?;
        let current = path.symlink_metadata()?;
        if (original.dev(), original.ino()) == (current.dev(), current.ino())
            && (!empty_only || current.len() == 0)
        {
            std::fs::remove_file(path)?;
        }
        Ok(())
    };
    if let Err(error) = cleanup()
        && error.kind() != io::ErrorKind::NotFound
    {
        return SqliteJournalError::Sqlite {
            detail: format!("{cause}. Failed to remove {}: {error}", path.display()),
        };
    }
    cause
}

fn map_io(error: io::Error) -> SqliteJournalError {
    SqliteJournalError::Sqlite {
        detail: error.to_string(),
    }
}

// SQLite uses the database permissions when creating its WAL and shared
// memory files. Reserve the new path privately before SQLite writes any data.
fn create_database_file(path: &Path) -> Result<(File, Connection), SqliteJournalError> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                SqliteJournalError::DatabaseAlreadyExists {
                    path: path.to_path_buf(),
                }
            } else {
                map_io(error)
            }
        })?;
    let connection = require_absent_sidecars(path)
        .and_then(|()| {
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(map_sqlite)
        })
        .map_err(|error| cleanup_failed_database(path, &file, true, error))?;
    Ok((file, connection))
}

impl SqliteRuntimeJournal {
    pub fn create(
        path: impl AsRef<Path>,
        session_id: SessionId,
    ) -> Result<Self, SqliteJournalError> {
        let path = path.as_ref();
        let (created_file, mut connection) = create_database_file(path)?;
        // SQLite can fall back to a read-only connection and fail on the first write.
        if let Err(error) = configure_connection(&connection)
            .and_then(|()| initialize_schema(&mut connection, &session_id, path))
        {
            drop(connection);
            return Err(cleanup_failed_database(path, &created_file, true, error));
        }
        Self::load(connection, session_id, Replay::Normal)
    }

    /// Create an independent, empty Session in an existing Runtime database.
    ///
    /// Unlike [`Self::fork_from_checkpoint`], this does not record lineage or
    /// inherit any ledger prefix. The Session header and its empty projection
    /// are inserted together so a duplicate ID cannot leave a partial row.
    pub fn create_in_database(
        path: impl AsRef<Path>,
        session_id: SessionId,
    ) -> Result<Self, SqliteJournalError> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(SqliteJournalError::DatabaseNotFound {
                path: path.to_path_buf(),
            });
        }
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(map_sqlite)?;
        validate_database_header(&connection)?;
        configure_connection(&connection)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        validate_database_contract(&transaction)?;
        validate_foreign_keys(&transaction)?;
        let exists = transaction
            .query_row(
                "SELECT 1 FROM runtime_sessions WHERE session_id = ?1",
                [session_id.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(map_sqlite)?
            .is_some();
        if exists {
            return Err(SqliteJournalError::SessionAlreadyExists { session_id });
        }
        transaction
            .execute(
                "INSERT INTO runtime_sessions(session_id) VALUES (?1)",
                [session_id.as_str()],
            )
            .map_err(map_sqlite)?;
        transaction
            .execute(
                "INSERT INTO runtime_projection(session_id, revision, last_event_sequence)
                 VALUES (?1, 0, 0)",
                [session_id.as_str()],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        Self::load(connection, session_id, Replay::Normal)
    }

    pub fn open(path: impl AsRef<Path>, session_id: SessionId) -> Result<Self, SqliteJournalError> {
        JournalOpen::from(session_id).open(path.as_ref())
    }

    pub fn open_read_only(
        path: impl AsRef<Path>,
        session_id: SessionId,
    ) -> Result<Self, SqliteJournalError> {
        Self::open_snapshot(
            path.as_ref(),
            session_id,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
            Replay::Normal,
        )
    }

    fn open_snapshot(
        path: &Path,
        session_id: SessionId,
        flags: OpenFlags,
        replay: Replay<'_>,
    ) -> Result<Self, SqliteJournalError> {
        if !path.exists() {
            return Err(SqliteJournalError::DatabaseNotFound {
                path: path.to_path_buf(),
            });
        }
        let connection = Connection::open_with_flags(path, flags).map_err(map_sqlite)?;
        configure_busy_timeout(&connection)?;
        Self::load(connection, session_id, replay)
    }

    pub fn read_session_descriptor(
        database_path: impl AsRef<Path>,
        session_id: SessionId,
    ) -> Result<SessionDescriptor, SqliteJournalError> {
        let database_path = database_path.as_ref();
        if !database_path.exists() {
            return Err(SqliteJournalError::DatabaseNotFound {
                path: database_path.to_path_buf(),
            });
        }
        let connection =
            Connection::open_with_flags(database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(map_sqlite)?;
        configure_busy_timeout(&connection)?;
        let descriptor_json = connection
            .query_row(
                "SELECT descriptor_json FROM runtime_sessions WHERE session_id = ?1",
                [session_id.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(map_sqlite)?
            .ok_or(SqliteJournalError::SessionNotFound { session_id })?
            .ok_or(SqliteJournalError::SessionDescriptorMissing)?;
        decode_descriptor(&descriptor_json).map_err(|detail| SqliteJournalError::Codec { detail })
    }

    pub fn list_sessions(
        path: impl AsRef<Path>,
    ) -> Result<Vec<SessionCatalogEntry>, SqliteJournalError> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(SqliteJournalError::DatabaseNotFound {
                path: path.to_path_buf(),
            });
        }
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(map_sqlite)?;
        configure_busy_timeout(&connection)?;
        let read_snapshot = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        // Full foreign-key and replay validation belongs to open/recovery.
        // The catalog checks the database contract and its metadata rows only.
        validate_database_contract(&read_snapshot)?;
        let sessions = session_catalog::read_entries(&read_snapshot, None)?;
        read_snapshot.commit().map_err(map_sqlite)?;
        Ok(sessions)
    }

    /// Read at most 8192 characters of the first locally accepted input.
    /// Forks with no local input return `None`, even when they inherit history.
    pub fn first_request_preview(
        path: impl AsRef<Path>,
        session_id: SessionId,
    ) -> Result<Option<SessionFirstRequestPreview>, SqliteJournalError> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(SqliteJournalError::DatabaseNotFound {
                path: path.to_path_buf(),
            });
        }
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(map_sqlite)?;
        configure_busy_timeout(&connection)?;
        let read_snapshot = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        validate_database_contract(&read_snapshot)?;
        let preview = read_first_request_preview(&read_snapshot, &session_id)?;
        read_snapshot.commit().map_err(map_sqlite)?;
        Ok(preview)
    }

    fn load(
        mut connection: Connection,
        session_id: SessionId,
        replay: Replay<'_>,
    ) -> Result<Self, SqliteJournalError> {
        let read_snapshot = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        validate_database_contract(&read_snapshot)?;
        validate_foreign_keys(&read_snapshot)?;
        let header = load_session_header(&read_snapshot, &session_id)?;
        coding_tasks::validate_session_coding_facts(&read_snapshot, &session_id)?;
        load_workspace_bindings(&read_snapshot, &session_id)?;
        let initial = SessionState::new_with_context(
            session_id.clone(),
            header.initial_context_epoch,
            header.initial_compacted_ledger_entries,
        );
        let loaded = load_database_state_with_replay(&read_snapshot, &initial, replay)?;
        load_input_materials(&read_snapshot, &session_id)?;
        load_durable_input_selections(&read_snapshot, &session_id)?;
        read_snapshot.commit().map_err(map_sqlite)?;
        Ok(Self {
            connection,
            session_id,
            initial,
            projection: loaded.projection,
            records: loaded.records,
            ledger: loaded.effective_ledger,
            descriptor: header.descriptor,
            lineage: header.lineage,
            last_event_sequence: loaded.last_sequence,
            commit_observer: None,
        })
    }

    pub fn projection(&self) -> &SessionState {
        &self.projection
    }

    pub fn records(&self) -> &[ExecutionTransaction] {
        &self.records
    }

    pub fn ledger(&self) -> &[SemanticLedgerEntry] {
        &self.ledger.entries
    }

    pub fn lineage(&self) -> Option<&SessionLineage> {
        self.lineage.as_ref()
    }

    pub fn session_descriptor(&self) -> Option<&SessionDescriptor> {
        self.descriptor.as_ref()
    }

    /// Read the user-assigned Session name from the current database row.
    pub fn session_name(&self) -> Result<Option<String>, SqliteJournalError> {
        self.connection
            .query_row(
                "SELECT name FROM runtime_sessions WHERE session_id = ?1",
                [self.session_id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?
            .ok_or_else(|| SqliteJournalError::SessionNotFound {
                session_id: self.session_id.clone(),
            })
    }

    /// Set a trimmed name or clear it with `None`, without changing history.
    pub fn set_session_name(&self, name: Option<&str>) -> Result<(), SqliteJournalError> {
        let name = match name {
            Some(name) => {
                let trimmed = name.trim();
                if trimmed.is_empty()
                    || trimmed.chars().count() > 200
                    || name
                        .chars()
                        .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
                {
                    return Err(SqliteJournalError::SessionNameInvalid);
                }
                Some(trimmed)
            }
            None => None,
        };
        let updated = self
            .connection
            .execute(
                "UPDATE runtime_sessions SET name = ?1 WHERE session_id = ?2",
                params![name, self.session_id.as_str()],
            )
            .map_err(map_sqlite)?;
        if updated == 0 {
            return Err(SqliteJournalError::SessionNotFound {
                session_id: self.session_id.clone(),
            });
        }
        Ok(())
    }

    /// Read the authoritative FIFO for this Session.  Adapters may retain a
    /// display snapshot, but every reopen and mutation comes back here.
    pub fn follow_up_queue(&self) -> Result<Vec<FollowUpQueueEntry>, SqliteJournalError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT queue_id, kind, input, attachments_json
                 FROM follow_up_queue
                 WHERE session_id = ?1
                 ORDER BY ordinal",
            )
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([self.session_id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(map_sqlite)?;
        rows.map(|row| {
            let (queue_id, kind, input, attachments_json) = row.map_err(map_sqlite)?;
            let (attachments, captured_attachments) =
                decode_follow_up_queue_attachments(&attachments_json)?;
            Ok(FollowUpQueueEntry {
                queue_id,
                kind: FollowUpQueueKind::from_str(&kind)?,
                input,
                attachments,
                captured_attachments,
            })
        })
        .collect()
    }

    pub fn follow_up_queue_entry(
        &self,
        queue_id: &str,
    ) -> Result<Option<FollowUpQueueEntry>, SqliteJournalError> {
        let row = self.connection.query_row(
            "SELECT kind, input, attachments_json FROM follow_up_queue WHERE session_id = ?1 AND queue_id = ?2",
            params![self.session_id.as_str(), queue_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
        ).optional().map_err(map_sqlite)?;
        row.map(|(kind, input, json)| {
            let (attachments, captured_attachments) = decode_follow_up_queue_attachments(&json)?;
            Ok(FollowUpQueueEntry {
                queue_id: queue_id.to_owned(),
                kind: FollowUpQueueKind::from_str(&kind)?,
                input,
                attachments,
                captured_attachments,
            })
        })
        .transpose()
    }

    /// Resolve a specific acceptance transaction, without using current Turn or text equality.
    pub fn user_input_accepted(
        &self,
        command_id: &CommandId,
        turn_id: &TurnId,
        queue_id: Option<&str>,
    ) -> Result<bool, SqliteJournalError> {
        let source = self.connection.query_row(
            "SELECT started_queue_id FROM runtime_commands WHERE session_id = ?1 AND command_id = ?2",
            params![self.session_id.as_str(), command_id.as_str()], |row| row.get::<_, Option<String>>(0),
        ).optional().map_err(map_sqlite)?;
        let Some(source) = source else {
            return Ok(false);
        };
        if source.as_deref() != queue_id {
            return Ok(false);
        }
        let mut statement = self.connection.prepare(
            "SELECT payload_json FROM execution_events WHERE session_id = ?1 AND command_id = ?2 ORDER BY ordinal",
        ).map_err(map_sqlite)?;
        let rows = statement
            .query_map(
                params![self.session_id.as_str(), command_id.as_str()],
                |row| row.get::<_, String>(0),
            )
            .map_err(map_sqlite)?;
        let mut accepted_event = false;
        for row in rows {
            let event = decode_event(&row.map_err(map_sqlite)?).map_err(|error| {
                SqliteJournalError::Codec {
                    detail: error.to_string(),
                }
            })?;
            accepted_event |= matches!(event,
                codepursuit_core::ReducerEvent::TurnStarted { turn_id: ref id } |
                codepursuit_core::ReducerEvent::TurnInputAccepted { turn_id: ref id } if id == turn_id);
        }
        if !accepted_event {
            return Ok(false);
        }
        let mut statement = self
            .connection
            .prepare(COMMAND_LEDGER_SQL)
            .map_err(map_sqlite)?;
        let ledger = load_ledger(
            &mut statement,
            &self.session_id,
            command_id,
            &ProposalMap::new(),
            1,
            None,
        )?;
        Ok(ledger.iter().any(|entry| matches!(entry,
            SemanticLedgerEntry::UserInputAccepted { turn_id: id, source: TurnInputSource::User, .. } if id == turn_id)))
    }

    /// Resolve an enqueue whose row may already have been consumed by a Turn.
    pub fn queued_input_accepted(&self, queue_id: &str) -> Result<bool, SqliteJournalError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT command.command_id, event.turn_id
             FROM runtime_commands AS command
             JOIN execution_events AS event
               ON event.session_id = command.session_id
              AND event.command_id = command.command_id AND event.ordinal = 0
             WHERE command.session_id = ?1 AND command.started_queue_id = ?2",
            )
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map(params![self.session_id.as_str(), queue_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(map_sqlite)?;
        for row in rows {
            let (command_id, turn_id) = row.map_err(map_sqlite)?;
            let command_id =
                CommandId::new(command_id).map_err(|error| corrupt(error.to_string()))?;
            let turn_id = TurnId::new(turn_id).map_err(|error| corrupt(error.to_string()))?;
            if self.user_input_accepted(&command_id, &turn_id, Some(queue_id))? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn new_follow_up_queue_id() -> String {
        next_follow_up_queue_id()
    }

    pub fn new_input_material_id() -> String {
        format!("material-{}", new_storage_identity(b"input-material"))
    }

    pub fn validate_recovered_input(input: &RecoveredInput) -> Result<(), SqliteJournalError> {
        encode_recovered_input(input).map(|_| ())
    }

    pub fn input_draft(&self) -> Result<Option<SessionInputDraft>, SqliteJournalError> {
        load_input_draft(&self.connection, &self.session_id)
    }

    pub fn input_draft_version(&self) -> Result<u64, SqliteJournalError> {
        let version = self
            .connection
            .query_row(
                "SELECT version FROM session_input_drafts WHERE session_id = ?1",
                [self.session_id.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        version
            .map(|value| from_sqlite_u64(value, "input draft version"))
            .transpose()
            .map(|value| value.unwrap_or(0))
    }

    pub fn recovered_inputs(&self) -> Result<Vec<RecoveredInput>, SqliteJournalError> {
        load_recovered_inputs(&self.connection, &self.session_id)
    }

    pub fn recovered_input(
        &self,
        recovery_id: &str,
    ) -> Result<Option<RecoveredInput>, SqliteJournalError> {
        load_recovered_input(&self.connection, &self.session_id, recovery_id)
    }

    pub fn input_submission(
        &self,
        recovery_id: &str,
        version: u64,
    ) -> Result<Option<InputSubmission>, SqliteJournalError> {
        Ok(
            load_recovered_row(&self.connection, &self.session_id, recovery_id)?
                .filter(|row| row.canonical.version == version)
                .and_then(|row| row.submission),
        )
    }

    pub fn reserve_input(
        &mut self,
        input: &RecoveredInput,
        submission: &InputSubmission,
    ) -> Result<InputConsumption, SqliteJournalError> {
        if submission.state != RecoveredInputState::Pending {
            return Err(input_conflict("reservation must be pending"));
        }
        let payload = encode_recovered_input(input)?;
        let submission_json =
            encode_input_submission(&input.recovery_id, input.version, submission)?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        if recovery_edit_binding(&transaction, &self.session_id)?
            .is_some_and(|(id, _)| id == input.recovery_id)
        {
            return Err(input_conflict(
                "save or cancel the recovery edit before submitting",
            ));
        }
        let existing = load_recovered_row(&transaction, &self.session_id, &input.recovery_id)?;
        match existing {
            Some(row) => {
                if row.canonical.version > input.version
                    || (row.canonical.version == input.version
                        && (row.canonical.input != input.input
                            || row.canonical.attachments != input.attachments))
                {
                    return Err(input_conflict(format!(
                        "recovered input {} has changed",
                        input.recovery_id
                    )));
                }
                if let Some(old) = &row.submission {
                    if row.canonical.version != input.version {
                        return Err(input_conflict("cannot replace a bound recovered input"));
                    }
                    if old == submission {
                        return Ok(InputConsumption::Pending {
                            recovery_id: input.recovery_id.clone(),
                            version: input.version,
                        });
                    }
                    if old.state != RecoveredInputState::Rejected {
                        return Err(input_conflict("input submission is not rejected"));
                    }
                    if old.attempt == submission.attempt {
                        return Err(input_conflict(
                            "a rejected submission requires a new attempt",
                        ));
                    }
                } else if row.canonical.version == input.version
                    && !matches!(
                        submission.source.as_ref(),
                        Some(InputConsumption::Recovery { .. })
                    )
                    && row.canonical != *input
                {
                    return Err(input_conflict("recovered input identity is already in use"));
                }
                if row.submission.is_none()
                    && row.canonical.version == input.version
                    && matches!(
                        submission.source.as_ref(),
                        Some(InputConsumption::Recovery { .. })
                    )
                    && row.canonical.state != RecoveredInputState::Rejected
                {
                    return Err(input_conflict(
                        "only rejected recovery input can be resubmitted",
                    ));
                }
                if row.canonical.version == input.version {
                    check_recovered_record_size(&row.canonical, &row.payload, &submission_json)?;
                    transaction.execute(
                        "UPDATE recovered_inputs SET submission_json = ?1 WHERE session_id = ?2 AND recovery_id = ?3",
                        params![submission_json, self.session_id.as_str(), input.recovery_id],
                    ).map_err(map_sqlite)?;
                } else {
                    check_recovered_record_size(input, &payload, &submission_json)?;
                    transaction.execute(
                        "UPDATE recovered_inputs SET version = ?1, input = ?2, payload_json = ?3, submission_json = ?4 WHERE session_id = ?5 AND recovery_id = ?6",
                        params![to_sqlite_u64(input.version, "recovered input version")?, input.input, payload, submission_json, self.session_id.as_str(), input.recovery_id],
                    ).map_err(map_sqlite)?;
                }
            }
            None => {
                check_recovered_record_size(input, &payload, &submission_json)?;
                let (count, ordinal): (i64, i64) = transaction.query_row(
                    "SELECT count(*), coalesce(max(ordinal), 0) + 1 FROM recovered_inputs WHERE session_id = ?1",
                    [self.session_id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)),
                ).map_err(map_sqlite)?;
                if count >= MAX_RECOVERED_INPUTS as i64 {
                    return Err(SqliteJournalError::RecoveredInputCapacity {
                        maximum: MAX_RECOVERED_INPUTS,
                    });
                }
                transaction.execute(
                    "INSERT INTO recovered_inputs(session_id, recovery_id, ordinal, version, input, payload_json, submission_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![self.session_id.as_str(), input.recovery_id, ordinal, to_sqlite_u64(input.version, "recovered input version")?, input.input, payload, submission_json],
                ).map_err(map_sqlite)?;
            }
        }
        if let Some(InputConsumption::Composer { version }) = submission.source.as_ref() {
            consume_composer(&transaction, &self.session_id, *version)?;
        }
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::SessionInputDraftOutcomeUnknown {
                operation: "reserve input",
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(InputConsumption::Pending {
            recovery_id: input.recovery_id.clone(),
            version: input.version,
        })
    }

    pub fn update_input_submission(
        &mut self,
        recovery_id: &str,
        version: u64,
        submission: &InputSubmission,
    ) -> Result<(), SqliteJournalError> {
        let json = encode_input_submission(recovery_id, version, submission)?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let row = load_recovered_row(&transaction, &self.session_id, recovery_id)?
            .filter(|row| row.canonical.version == version)
            .ok_or_else(|| input_conflict("recovered input is missing or has changed"))?;
        let old = row
            .submission
            .as_ref()
            .ok_or_else(|| input_conflict("input submission is missing"))?;
        if old.attempt != submission.attempt || old.source != submission.source {
            return Err(input_conflict(
                "input submission attempt or source has changed",
            ));
        }
        if old.state == RecoveredInputState::Rejected
            && submission.state != RecoveredInputState::Rejected
        {
            return Err(input_conflict(
                "rejected submission must be reserved as a new attempt",
            ));
        }
        check_recovered_record_size(&row.canonical, &row.payload, &json)?;
        transaction.execute(
            "UPDATE recovered_inputs SET submission_json = ?1 WHERE session_id = ?2 AND recovery_id = ?3 AND version = ?4",
            params![json, self.session_id.as_str(), recovery_id, to_sqlite_u64(version, "recovered input version")?],
        ).map_err(map_sqlite)?;
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::SessionInputDraftOutcomeUnknown {
                operation: "update input submission",
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(())
    }

    pub fn recovery_edit(&self) -> Result<Option<RecoveryEditSnapshot>, SqliteJournalError> {
        load_recovery_edit(&self.connection, &self.session_id)
    }

    pub fn save_recovery_edit(
        &mut self,
        original: &RecoveredInput,
        edit: &RecoveryEditSnapshot,
    ) -> Result<(), SqliteJournalError> {
        if original.recovery_id != edit.recovery_id || original.version != edit.base_version {
            return Err(SqliteJournalError::InputVersionConflict {
                detail: "recovery edit does not match its original input".to_owned(),
            });
        }
        if original.state != RecoveredInputState::Rejected {
            return Err(input_conflict("only rejected input can be edited"));
        }
        let original_payload = encode_recovered_input(original)?;
        let attachments_json = encode_input_draft_attachments(&edit.input, &edit.attachments)?;
        let base_version = to_sqlite_u64(edit.base_version, "recovered input version")?;
        let edit_version = to_sqlite_u64(edit.edit_version, "recovery edit version")?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let binding = recovery_edit_binding(&transaction, &self.session_id)?;
        if binding
            .as_ref()
            .is_some_and(|(id, version)| id != &edit.recovery_id || *version != edit.base_version)
        {
            return Err(SqliteJournalError::InputVersionConflict {
                detail: "another recovery edit is already saved".to_owned(),
            });
        }
        let saved = load_recovered_row(&transaction, &self.session_id, &original.recovery_id)?;
        match saved {
            Some(row) if row.canonical.version == original.version => {
                if row
                    .submission
                    .as_ref()
                    .is_some_and(|submission| submission.state != RecoveredInputState::Rejected)
                    || row.canonical.input != original.input
                    || row.canonical.attachments != original.attachments
                    || (row.submission.is_none() && row.payload != original_payload)
                {
                    return Err(SqliteJournalError::InputVersionConflict {
                        detail: format!("recovered input {} has changed", original.recovery_id),
                    });
                }
            }
            Some(row)
                if row.canonical.version < original.version
                    && binding.is_none()
                    && row.submission.is_none() =>
            {
                transaction.execute(
                    "UPDATE recovered_inputs SET version = ?1, input = ?2, payload_json = ?3 WHERE session_id = ?4 AND recovery_id = ?5",
                    params![base_version, original.input, original_payload, self.session_id.as_str(), original.recovery_id],
                ).map_err(map_sqlite)?;
            }
            None if binding.is_none() => {
                let (count, ordinal): (i64, i64) = transaction.query_row(
                    "SELECT count(*), coalesce(max(ordinal), 0) + 1 FROM recovered_inputs WHERE session_id = ?1",
                    [self.session_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                ).map_err(map_sqlite)?;
                if count >= MAX_RECOVERED_INPUTS as i64 {
                    return Err(SqliteJournalError::RecoveredInputCapacity {
                        maximum: MAX_RECOVERED_INPUTS,
                    });
                }
                transaction.execute(
                    "INSERT INTO recovered_inputs(session_id, recovery_id, ordinal, version, input, payload_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![self.session_id.as_str(), original.recovery_id, ordinal, base_version, original.input, original_payload],
                ).map_err(map_sqlite)?;
            }
            _ => {
                return Err(SqliteJournalError::InputVersionConflict {
                    detail: format!("recovered input {} has changed", original.recovery_id),
                });
            }
        }
        let changed = transaction.execute(
            "INSERT INTO session_recovery_edits(session_id, recovery_id, base_version, edit_version, input, attachments_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(session_id) DO UPDATE SET edit_version = excluded.edit_version,
                 input = excluded.input, attachments_json = excluded.attachments_json
             WHERE session_recovery_edits.recovery_id = excluded.recovery_id
               AND session_recovery_edits.base_version = excluded.base_version
               AND (excluded.edit_version > session_recovery_edits.edit_version OR
                   (excluded.edit_version = session_recovery_edits.edit_version
                    AND excluded.input = session_recovery_edits.input
                    AND excluded.attachments_json = session_recovery_edits.attachments_json))",
            params![self.session_id.as_str(), edit.recovery_id, base_version, edit_version, edit.input, attachments_json],
        ).map_err(map_sqlite)?;
        if changed == 0 {
            return Err(SqliteJournalError::InputVersionConflict {
                detail: "recovery edit is older than, or differs from, the saved version"
                    .to_owned(),
            });
        }
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::SessionInputDraftOutcomeUnknown {
                operation: "save recovery edit",
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(())
    }

    pub fn cancel_recovery_edit(
        &mut self,
        recovery_id: &str,
        base_version: u64,
    ) -> Result<(), SqliteJournalError> {
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        if let Some((id, version)) = recovery_edit_binding(&transaction, &self.session_id)? {
            if id != recovery_id || version != base_version {
                return Err(SqliteJournalError::InputVersionConflict {
                    detail: "another recovery edit is already saved".to_owned(),
                });
            }
            clear_recovery_edit(&transaction, &self.session_id, recovery_id, base_version)?;
        } else {
            return Ok(());
        }
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::SessionInputDraftOutcomeUnknown {
                operation: "cancel recovery edit",
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(())
    }

    pub fn input_material(
        &self,
        material_id: &str,
    ) -> Result<Option<LocalInputMaterial>, SqliteJournalError> {
        load_input_material(&self.connection, &self.session_id, material_id)
    }

    pub fn input_materials(&self) -> Result<Vec<LocalInputMaterial>, SqliteJournalError> {
        load_input_materials(&self.connection, &self.session_id)
    }

    /// Publish immutable text first, then durably add its preallocated identity.
    pub fn create_input_material(
        &mut self,
        cas_root: impl AsRef<Path>,
        material_id: &str,
        text: &str,
    ) -> Result<LocalInputMaterial, SqliteJournalError> {
        InputAttachmentPath::material(material_id, 1).map_err(|error| {
            SqliteJournalError::InputMaterialInvalid {
                detail: error.to_string(),
            }
        })?;
        if text.is_empty() || text.contains('\0') || text.len() > MAX_INPUT_MATERIAL_BYTES {
            return Err(SqliteJournalError::InputMaterialInvalid {
                detail: format!(
                    "text must be nonempty UTF-8 without NUL and at most {MAX_INPUT_MATERIAL_BYTES} bytes"
                ),
            });
        }
        let input = crate::MutationBlobInput::new(
            text.as_bytes().to_vec(),
            "text/plain",
            CasSensitivity::Workspace,
        )
        .map_err(|error| SqliteJournalError::InputMaterialInvalid {
            detail: error.to_string(),
        })?;
        let expected_blob = input.reference();
        let store = open_bound_cas_store(&self.connection, cas_root.as_ref())?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        if let Some(existing) = load_input_material(&transaction, &self.session_id, material_id)? {
            return if existing.source_blob == expected_blob {
                Ok(existing)
            } else {
                Err(SqliteJournalError::InputMaterialConflict {
                    material_id: material_id.to_owned(),
                })
            };
        }
        let materials = load_input_materials(&transaction, &self.session_id)?;
        let total = materials
            .iter()
            .map(|material| material.source_blob.size_bytes())
            .sum::<u64>();
        if materials.len() >= MAX_INPUT_MATERIALS
            || total + text.len() as u64 > MAX_INPUT_MATERIAL_BYTES as u64
        {
            return Err(SqliteJournalError::InputMaterialCapacity {
                maximum_items: MAX_INPUT_MATERIALS,
                maximum_bytes: MAX_INPUT_MATERIAL_BYTES,
            });
        }
        let source_blob = store.publish(BlobRole::Attachment, &input, &mut |_| {})?;
        let encoded = serde_json::to_string(&StoredCasBlobReferenceV2::from(&source_blob))
            .map_err(|error| SqliteJournalError::Codec {
                detail: error.to_string(),
            })?;
        transaction.execute(
            "INSERT INTO session_input_materials(session_id, material_id, source_blob_json) VALUES (?1, ?2, ?3)",
            params![self.session_id.as_str(), material_id, encoded],
        ).map_err(map_sqlite)?;
        notify(observer, SqliteCommitStage::BeforeCommit);
        store.revalidate_namespace()?;
        transaction
            .commit()
            .map_err(|error| SqliteJournalError::InputMaterialOutcomeUnknown {
                material_id: material_id.to_owned(),
                detail: error.to_string(),
            })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(LocalInputMaterial {
            material_id: material_id.to_owned(),
            source_blob,
        })
    }

    pub fn delete_input_material(&mut self, material_id: &str) -> Result<bool, SqliteJournalError> {
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let changed = transaction
            .execute(
                "DELETE FROM session_input_materials WHERE session_id = ?1 AND material_id = ?2",
                params![self.session_id.as_str(), material_id],
            )
            .map_err(map_sqlite)?
            != 0;
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction
            .commit()
            .map_err(|error| SqliteJournalError::InputMaterialOutcomeUnknown {
                material_id: material_id.to_owned(),
                detail: error.to_string(),
            })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(changed)
    }

    pub fn save_versioned_input_draft(
        &mut self,
        draft: &SessionInputDraft,
    ) -> Result<(), SqliteJournalError> {
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        write_versioned_input_draft(&transaction, &self.session_id, draft)?;
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::SessionInputDraftOutcomeUnknown {
                operation: "save composer",
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(())
    }

    pub fn save_input_snapshot(
        &mut self,
        composer: &SessionInputDraft,
        recovered: &[RecoveredInput],
    ) -> Result<(), SqliteJournalError> {
        if recovered.len() > MAX_RECOVERED_INPUTS {
            return Err(SqliteJournalError::RecoveredInputCapacity {
                maximum: MAX_RECOVERED_INPUTS,
            });
        }
        let mut identities = HashSet::new();
        let mut payloads = Vec::with_capacity(recovered.len());
        for input in recovered {
            if !identities.insert(input.recovery_id.clone()) {
                return Err(SqliteJournalError::InputVersionConflict {
                    detail: "duplicate recovery identity".to_owned(),
                });
            }
            payloads.push(encode_recovered_input(input)?);
        }
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        write_versioned_input_draft(&transaction, &self.session_id, composer)?;
        for row in load_recovered_rows(&transaction, &self.session_id)? {
            if row.submission.is_none() && !identities.contains(&row.canonical.recovery_id) {
                transaction.execute(
                    "DELETE FROM recovered_inputs WHERE session_id = ?1 AND recovery_id = ?2 AND submission_json IS NULL",
                    params![self.session_id.as_str(), row.canonical.recovery_id],
                ).map_err(map_sqlite)?;
            }
        }
        for (input, payload) in recovered.iter().zip(payloads) {
            let existing = load_recovered_row(&transaction, &self.session_id, &input.recovery_id)?;
            match existing {
                Some(row) if row.canonical.version == input.version => {
                    if row.canonical.input != input.input
                        || row.canonical.attachments != input.attachments
                        || (row.submission.is_none() && row.payload != payload)
                    {
                        return Err(input_conflict(format!(
                            "recovered input {} has changed",
                            input.recovery_id
                        )));
                    }
                }
                Some(row) if row.canonical.version < input.version => {
                    let payload = if let Some(submission) = row.submission {
                        if submission.state != RecoveredInputState::Rejected
                            || row.canonical.version.checked_add(1) != Some(input.version)
                            || input.attempt != submission.attempt
                            || input.state != submission.state
                            || input.reason != submission.reason
                        {
                            return Err(input_conflict(
                                "bound input cannot be changed by this snapshot",
                            ));
                        }
                        let mut merged = input.clone();
                        merged.attempt = submission.attempt;
                        merged.state = submission.state;
                        merged.reason = submission.reason;
                        encode_recovered_input(&merged)?
                    } else {
                        payload
                    };
                    transaction.execute(
                        "UPDATE recovered_inputs SET version = ?1, input = ?2, payload_json = ?3, submission_json = NULL WHERE session_id = ?4 AND recovery_id = ?5",
                        params![to_sqlite_u64(input.version, "recovered input version")?, input.input, payload, self.session_id.as_str(), input.recovery_id],
                    ).map_err(map_sqlite)?;
                }
                Some(_) => {
                    return Err(input_conflict(format!(
                        "recovered input {} has changed",
                        input.recovery_id
                    )));
                }
                None => {
                    let (count, ordinal): (i64, i64) = transaction.query_row(
                        "SELECT count(*), coalesce(max(ordinal), 0) + 1 FROM recovered_inputs WHERE session_id = ?1",
                        [self.session_id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)),
                    ).map_err(map_sqlite)?;
                    if count >= MAX_RECOVERED_INPUTS as i64 {
                        return Err(SqliteJournalError::RecoveredInputCapacity {
                            maximum: MAX_RECOVERED_INPUTS,
                        });
                    }
                    transaction.execute(
                        "INSERT INTO recovered_inputs(session_id, recovery_id, ordinal, version, input, payload_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![self.session_id.as_str(), input.recovery_id, ordinal, to_sqlite_u64(input.version, "recovered input version")?, input.input, payload],
                    ).map_err(map_sqlite)?;
                }
            }
        }
        transaction
            .execute(
                "DELETE FROM session_recovery_edits WHERE session_id = ?1 AND NOT EXISTS (
                SELECT 1 FROM recovered_inputs
                WHERE recovered_inputs.session_id = session_recovery_edits.session_id
                  AND recovered_inputs.recovery_id = session_recovery_edits.recovery_id
                  AND recovered_inputs.version = session_recovery_edits.base_version
             )",
                [self.session_id.as_str()],
            )
            .map_err(map_sqlite)?;
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::SessionInputDraftOutcomeUnknown {
                operation: "snapshot",
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(())
    }

    pub fn update_recovered_input(
        &mut self,
        expected_version: u64,
        input: &RecoveredInput,
    ) -> Result<bool, SqliteJournalError> {
        if expected_version.checked_add(1) != Some(input.version) {
            return Err(SqliteJournalError::InputVersionConflict {
                detail: "edited input must advance its version by one".to_owned(),
            });
        }
        let mut merged = input.clone();
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        if let Some(row) = load_recovered_row(&transaction, &self.session_id, &input.recovery_id)?
            && row.canonical.version == expected_version
            && let Some(submission) = row.submission
        {
            if submission.state != RecoveredInputState::Rejected {
                return Err(input_conflict("pending or unknown input cannot be edited"));
            }
            if input.attempt != submission.attempt
                || input.state != submission.state
                || input.reason != submission.reason
            {
                return Err(input_conflict(
                    "input submission has changed before editing",
                ));
            }
            merged.attempt = submission.attempt;
            merged.state = submission.state;
            merged.reason = submission.reason;
        }
        let payload = encode_recovered_input(&merged)?;
        let changed = transaction.execute(
            "UPDATE recovered_inputs SET version = ?1, input = ?2, payload_json = ?3, submission_json = NULL WHERE session_id = ?4 AND recovery_id = ?5 AND version = ?6",
            params![to_sqlite_u64(input.version, "recovered input version")?, input.input, payload, self.session_id.as_str(), input.recovery_id, to_sqlite_u64(expected_version, "recovered input version")?],
        ).map_err(map_sqlite)? != 0;
        if changed {
            clear_recovery_edit(
                &transaction,
                &self.session_id,
                &input.recovery_id,
                expected_version,
            )?;
        }
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::SessionInputDraftOutcomeUnknown {
                operation: "edit recovered input",
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(changed)
    }

    pub fn delete_recovered_input(
        &mut self,
        recovery_id: &str,
        version: u64,
    ) -> Result<bool, SqliteJournalError> {
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        if let Some(row) = load_recovered_row(&transaction, &self.session_id, recovery_id)?
            && row.canonical.version == version
            && row
                .submission
                .as_ref()
                .is_some_and(|submission| submission.state != RecoveredInputState::Rejected)
        {
            return Err(input_conflict("pending or unknown input cannot be deleted"));
        }
        let changed = transaction.execute(
            "DELETE FROM recovered_inputs WHERE session_id = ?1 AND recovery_id = ?2 AND version = ?3",
            params![self.session_id.as_str(), recovery_id, to_sqlite_u64(version, "recovered input version")?],
        ).map_err(map_sqlite)? != 0;
        if changed {
            clear_recovery_edit(&transaction, &self.session_id, recovery_id, version)?;
        }
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::SessionInputDraftOutcomeUnknown {
                operation: "delete recovered input",
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(changed)
    }

    pub fn save_input_draft(
        &mut self,
        input: String,
        attachments: Vec<InputAttachmentSelection>,
    ) -> Result<(), SqliteJournalError> {
        let clear = input.is_empty() && attachments.is_empty();
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        write_input_draft(&transaction, &self.session_id, &input, &attachments)?;
        transaction.commit().map_err(
            |error| SqliteJournalError::SessionInputDraftOutcomeUnknown {
                operation: if clear { "clear" } else { "save" },
                detail: error.to_string(),
            },
        )
    }

    pub fn check_follow_up_queue_admission(
        &self,
        input: &str,
        attachments: &[InputAttachmentSelection],
        captured_attachments: &[InputAttachment],
    ) -> Result<(), SqliteJournalError> {
        let _ = encode_follow_up_queue_payload(input, attachments, captured_attachments)?;
        let count = self
            .connection
            .query_row(
                "SELECT count(*) FROM follow_up_queue WHERE session_id = ?1",
                [self.session_id.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .map_err(map_sqlite)?;
        if usize::try_from(count).unwrap_or(usize::MAX) >= MAX_FOLLOW_UP_QUEUE_ITEMS {
            return Err(SqliteJournalError::FollowUpQueueFull {
                maximum: MAX_FOLLOW_UP_QUEUE_ITEMS,
            });
        }
        Ok(())
    }

    pub fn enqueue_follow_up(
        &mut self,
        input: String,
        attachments: Vec<InputAttachmentSelection>,
        captured_attachments: Vec<InputAttachment>,
        kind: FollowUpQueueKind,
    ) -> Result<FollowUpQueueEntry, SqliteJournalError> {
        self.enqueue_follow_up_with_id(
            Self::new_follow_up_queue_id(),
            input,
            attachments,
            captured_attachments,
            kind,
            None,
        )
    }

    pub fn enqueue_follow_up_with_id(
        &mut self,
        queue_id: String,
        input: String,
        attachments: Vec<InputAttachmentSelection>,
        captured_attachments: Vec<InputAttachment>,
        kind: FollowUpQueueKind,
        consumption: Option<&InputConsumption>,
    ) -> Result<FollowUpQueueEntry, SqliteJournalError> {
        let attachments_json =
            encode_follow_up_queue_payload(&input, &attachments, &captured_attachments)?;
        if queue_id.is_empty() || matches!(consumption, Some(InputConsumption::Queue { .. })) {
            return Err(SqliteJournalError::InputVersionConflict {
                detail: "invalid queue identity or queue source".to_owned(),
            });
        }
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let count = transaction
            .query_row(
                "SELECT count(*) FROM follow_up_queue WHERE session_id = ?1",
                [self.session_id.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .map_err(map_sqlite)?;
        if usize::try_from(count).unwrap_or(usize::MAX) >= MAX_FOLLOW_UP_QUEUE_ITEMS {
            return Err(SqliteJournalError::FollowUpQueueFull {
                maximum: MAX_FOLLOW_UP_QUEUE_ITEMS,
            });
        }
        let ordinal = transaction
            .query_row(
                "SELECT coalesce(max(ordinal), 0) + 1
                 FROM follow_up_queue WHERE session_id = ?1",
                [self.session_id.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .map_err(map_sqlite)?;
        transaction
            .execute(
                "INSERT INTO follow_up_queue(
                     session_id, queue_id, ordinal, kind, input, attachments_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    self.session_id.as_str(),
                    queue_id,
                    ordinal,
                    kind.as_str(),
                    input,
                    attachments_json,
                ],
            )
            .map_err(map_sqlite)?;
        let consumer = InputAttempt::Enqueue {
            queue_id: queue_id.clone(),
        };
        consume_input(&transaction, &self.session_id, consumption, Some(&consumer))?;
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction
            .commit()
            .map_err(|error| SqliteJournalError::FollowUpQueueOutcomeUnknown {
                operation: "enqueue",
                queue_id: Some(queue_id.clone()),
                detail: error.to_string(),
            })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(FollowUpQueueEntry {
            queue_id,
            kind,
            input,
            attachments,
            captured_attachments,
        })
    }

    /// Move an existing item to the front without changing its admission snapshot.
    pub fn prioritize_follow_up(&mut self, queue_id: &str) -> Result<(), SqliteJournalError> {
        let session_id = self.session_id.as_str();
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let order = transaction
            .prepare(
                "SELECT ordinal, queue_id FROM follow_up_queue
                 WHERE session_id = ?1 ORDER BY ordinal",
            )
            .map_err(map_sqlite)?
            .query_map([session_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(map_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        let index = order
            .iter()
            .position(|(_, id)| id == queue_id)
            .ok_or_else(|| SqliteJournalError::FollowUpQueueNotFound {
                queue_id: queue_id.to_owned(),
            })?;
        if index == 0 {
            return transaction.commit().map_err(map_sqlite);
        }

        // SQLite checks uniqueness after each row. Park the selected item in the
        // first free positive slot, then rotate only the prefix into each vacated slot.
        let mut free = 1;
        for (ordinal, _) in &order {
            if *ordinal != free {
                break;
            }
            free += 1;
        }
        {
            let mut update = transaction
                .prepare(
                    "UPDATE follow_up_queue SET ordinal = ?3
                     WHERE session_id = ?1 AND queue_id = ?2",
                )
                .map_err(map_sqlite)?;
            for (ordinal, id) in order[..=index].iter().rev() {
                update
                    .execute(params![session_id, id, free])
                    .map_err(map_sqlite)?;
                free = *ordinal;
            }
            update
                .execute(params![session_id, queue_id, free])
                .map_err(map_sqlite)?;
        }
        notify(&mut self.commit_observer, SqliteCommitStage::BeforeCommit);
        transaction
            .commit()
            .map_err(|error| SqliteJournalError::FollowUpQueueOutcomeUnknown {
                operation: "prioritize",
                queue_id: Some(queue_id.to_owned()),
                detail: error.to_string(),
            })?;
        notify(
            &mut self.commit_observer,
            SqliteCommitStage::AfterCommitBeforeAcknowledge,
        );
        Ok(())
    }

    pub fn clear_follow_up_queue(&mut self) -> Result<usize, SqliteJournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let count = transaction
            .execute(
                "DELETE FROM follow_up_queue WHERE session_id = ?1",
                [self.session_id.as_str()],
            )
            .map_err(map_sqlite)?;
        transaction
            .commit()
            .map_err(|error| SqliteJournalError::FollowUpQueueOutcomeUnknown {
                operation: "clear",
                queue_id: None,
                detail: error.to_string(),
            })?;
        Ok(count)
    }

    /// Remove exactly one queue item for TUI recall.  The returned entry is
    /// restored as an ordinary, unsaved composer draft by the adapter.
    pub fn recall_follow_up(
        &mut self,
        queue_id: &str,
    ) -> Result<Option<FollowUpQueueEntry>, SqliteJournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let entry = transaction
            .query_row(
                "SELECT kind, input, attachments_json
                 FROM follow_up_queue
                 WHERE session_id = ?1 AND queue_id = ?2",
                params![self.session_id.as_str(), queue_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(map_sqlite)?;
        let Some((kind, input, attachments_json)) = entry else {
            transaction.commit().map_err(map_sqlite)?;
            return Ok(None);
        };
        let (attachments, captured_attachments) =
            decode_follow_up_queue_attachments(&attachments_json)?;
        transaction
            .execute(
                "DELETE FROM follow_up_queue WHERE session_id = ?1 AND queue_id = ?2",
                params![self.session_id.as_str(), queue_id],
            )
            .map_err(map_sqlite)?;
        transaction
            .commit()
            .map_err(|error| SqliteJournalError::FollowUpQueueOutcomeUnknown {
                operation: "recall",
                queue_id: Some(queue_id.to_owned()),
                detail: error.to_string(),
            })?;
        Ok(Some(FollowUpQueueEntry {
            queue_id: queue_id.to_owned(),
            kind: FollowUpQueueKind::from_str(&kind)?,
            input,
            attachments,
            captured_attachments,
        }))
    }

    pub fn bind_session_descriptor(
        &mut self,
        descriptor: &SessionDescriptor,
    ) -> Result<(), SqliteJournalError> {
        let encoded =
            encode_descriptor(descriptor).map_err(|detail| SqliteJournalError::Codec { detail })?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let existing = transaction
            .query_row(
                "SELECT descriptor_json FROM runtime_sessions WHERE session_id = ?1",
                [self.session_id.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(map_sqlite)?;
        match existing {
            Some(current) if current != encoded => {
                return Err(SqliteJournalError::SessionDescriptorConflict);
            }
            Some(_) => {}
            None => {
                transaction
                    .execute(
                        "UPDATE runtime_sessions SET descriptor_json = ?2 WHERE session_id = ?1",
                        params![self.session_id.as_str(), encoded],
                    )
                    .map_err(map_sqlite)?;
            }
        }
        transaction.commit().map_err(map_sqlite)?;
        self.descriptor = Some(descriptor.clone());
        Ok(())
    }

    pub fn update_model_settings_with_observation(
        &mut self,
        model: ProviderModelIdentity,
        reasoning_effort: Option<String>,
        anthropic_thinking: Option<AnthropicThinkingSelection>,
        gemini_thinking: Option<GeminiThinkingSelection>,
        observed_limits: Option<ModelContextLimits>,
        limits_observed: bool,
    ) -> Result<(), SqliteJournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let current = transaction
            .query_row(
                "SELECT descriptor_json FROM runtime_sessions WHERE session_id = ?1",
                [self.session_id.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(map_sqlite)?
            .ok_or(SqliteJournalError::SessionDescriptorMissing)?;
        let current =
            decode_descriptor(&current).map_err(|detail| SqliteJournalError::Codec { detail })?;
        let preserve_limits = current.provider_target().model() == &model;
        let model_limits = if limits_observed {
            observed_limits
        } else if preserve_limits {
            current.model_limits().cloned()
        } else {
            None
        };
        let updated = SessionDescriptor::new(
            current.provider_target().with_model(model),
            current.configuration_snapshot().to_owned(),
        )
        .map_err(|error| SqliteJournalError::Codec {
            detail: error.to_string(),
        })?
        .with_collaboration_mode(current.collaboration_mode())
        .with_reasoning_effort(reasoning_effort)
        .with_service_tier(current.service_tier().cloned())
        .with_anthropic_speed(current.anthropic_speed().cloned())
        .with_anthropic_thinking(anthropic_thinking)
        .with_gemini_thinking(gemini_thinking)
        .with_response_language(current.response_language().map(str::to_owned))
        .with_model_limits(model_limits);
        let encoded =
            encode_descriptor(&updated).map_err(|detail| SqliteJournalError::Codec { detail })?;
        transaction
            .execute(
                "UPDATE runtime_sessions SET descriptor_json = ?2 WHERE session_id = ?1",
                params![self.session_id.as_str(), encoded],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        self.descriptor = Some(updated);
        Ok(())
    }

    pub fn update_collaboration_mode(
        &mut self,
        collaboration_mode: SessionCollaborationMode,
    ) -> Result<(), SqliteJournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let current = transaction
            .query_row(
                "SELECT descriptor_json FROM runtime_sessions WHERE session_id = ?1",
                [self.session_id.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(map_sqlite)?
            .ok_or(SqliteJournalError::SessionDescriptorMissing)?;
        let current =
            decode_descriptor(&current).map_err(|detail| SqliteJournalError::Codec { detail })?;
        let updated = current.with_collaboration_mode(collaboration_mode);
        let encoded =
            encode_descriptor(&updated).map_err(|detail| SqliteJournalError::Codec { detail })?;
        transaction
            .execute(
                "UPDATE runtime_sessions SET descriptor_json = ?2 WHERE session_id = ?1",
                params![self.session_id.as_str(), encoded],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        self.descriptor = Some(updated);
        Ok(())
    }

    pub fn update_response_language(
        &mut self,
        response_language: Option<String>,
    ) -> Result<(), SqliteJournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let current = transaction
            .query_row(
                "SELECT descriptor_json FROM runtime_sessions WHERE session_id = ?1",
                [self.session_id.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(map_sqlite)?
            .ok_or(SqliteJournalError::SessionDescriptorMissing)?;
        let current =
            decode_descriptor(&current).map_err(|detail| SqliteJournalError::Codec { detail })?;
        let updated = current.with_response_language(response_language);
        let encoded =
            encode_descriptor(&updated).map_err(|detail| SqliteJournalError::Codec { detail })?;
        transaction
            .execute(
                "UPDATE runtime_sessions SET descriptor_json = ?2 WHERE session_id = ?1",
                params![self.session_id.as_str(), encoded],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        self.descriptor = Some(updated);
        Ok(())
    }

    pub fn update_mcp_configuration_snapshot(
        &mut self,
        expected_current: &SessionDescriptor,
        configuration_snapshot: &str,
    ) -> Result<(), SqliteJournalError> {
        let expected_json = encode_descriptor(expected_current)
            .map_err(|detail| SqliteJournalError::Codec { detail })?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let current_json = transaction
            .query_row(
                "SELECT descriptor_json FROM runtime_sessions WHERE session_id = ?1",
                [self.session_id.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(map_sqlite)?
            .ok_or(SqliteJournalError::SessionDescriptorMissing)?;
        let current = decode_descriptor(&current_json)
            .map_err(|detail| SqliteJournalError::Codec { detail })?;
        if current != *expected_current || current_json != expected_json {
            return Err(SqliteJournalError::SessionDescriptorConflict);
        }
        let updated = current
            .with_configuration_snapshot(configuration_snapshot.to_owned())
            .map_err(|error| SqliteJournalError::Codec {
                detail: error.to_string(),
            })?;
        let encoded =
            encode_descriptor(&updated).map_err(|detail| SqliteJournalError::Codec { detail })?;
        if updated != current {
            let changed = transaction
                .execute(
                    "UPDATE runtime_sessions SET descriptor_json = ?2
                     WHERE session_id = ?1 AND descriptor_json = ?3",
                    params![self.session_id.as_str(), encoded, current_json],
                )
                .map_err(map_sqlite)?;
            if changed != 1 {
                return Err(SqliteJournalError::SessionDescriptorConflict);
            }
        }
        transaction.commit().map_err(map_sqlite)?;
        self.descriptor = Some(updated);
        Ok(())
    }

    pub fn verify_session_descriptor(
        &self,
        descriptor: &SessionDescriptor,
    ) -> Result<(), SqliteJournalError> {
        match self.descriptor.as_ref() {
            Some(current) if current == descriptor => Ok(()),
            Some(_) => Err(SqliteJournalError::SessionDescriptorConflict),
            None => Err(SqliteJournalError::SessionDescriptorMissing),
        }
    }

    pub fn create_checkpoint(
        &mut self,
        checkpoint_id: CheckpointId,
        expected_revision: Revision,
    ) -> Result<Checkpoint, SqliteJournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let checkpoint = capture_checkpoint(
            &transaction,
            &self.session_id,
            &self.projection,
            self.ledger.len() as u64,
            checkpoint_id,
            CheckpointPurpose::Rewind,
            expected_revision,
        )?;
        insert_checkpoint(&transaction, &checkpoint)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(checkpoint)
    }

    pub fn checkpoint(
        &self,
        checkpoint_id: &CheckpointId,
    ) -> Result<Checkpoint, SqliteJournalError> {
        let checkpoint = load_checkpoint_optional(
            &self.connection,
            checkpoint_id,
            Some(CheckpointPurpose::Rewind),
        )?
        .ok_or_else(|| SqliteJournalError::CheckpointNotFound {
            checkpoint_id: checkpoint_id.clone(),
        })?;
        if checkpoint.session_id() != &self.session_id {
            return Err(SqliteJournalError::CheckpointNotFound {
                checkpoint_id: checkpoint_id.clone(),
            });
        }
        Ok(checkpoint)
    }

    pub fn latest_checkpoint(&self) -> Result<Option<Checkpoint>, SqliteJournalError> {
        let checkpoint_id = self
            .connection
            .query_row(
                "SELECT checkpoint_id FROM checkpoints
                 WHERE session_id = ?1 AND purpose = 'rewind'
                 ORDER BY revision DESC, last_event_sequence DESC, checkpoint_id DESC
                 LIMIT 1",
                [self.session_id.as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(map_sqlite)?
            .map(|value| CheckpointId::new(value).map_err(|error| corrupt(error.to_string())))
            .transpose()?;
        checkpoint_id
            .as_ref()
            .map(|checkpoint_id| {
                load_checkpoint_optional(
                    &self.connection,
                    checkpoint_id,
                    Some(CheckpointPurpose::Rewind),
                )
            })
            .transpose()
            .map(Option::flatten)
    }

    /// Fork the complete current conversation into a new Session without
    /// changing workspace files or creating a user-selectable rewind point.
    /// The parent must be terminal or empty at the expected revision, with
    /// every managed mutation finalized and all configured Workspace bindings present.
    pub fn fork_current(
        &mut self,
        child_session_id: SessionId,
        expected_revision: Revision,
    ) -> Result<(), SqliteJournalError> {
        let checkpoint_id =
            CheckpointId::new(format!("fork-current:{}", child_session_id.as_str()))
                .map_err(|error| corrupt(error.to_string()))?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let checkpoint = capture_checkpoint(
            &transaction,
            &self.session_id,
            &self.projection,
            self.ledger.len() as u64,
            checkpoint_id,
            CheckpointPurpose::Fork,
            expected_revision,
        )?;
        insert_checkpoint(&transaction, &checkpoint)?;
        insert_checkpoint_child(&transaction, &checkpoint, &child_session_id, None)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(())
    }

    /// List user Turn starts from oldest to newest, including inherited ones.
    pub fn fork_requests(&self) -> Vec<SessionForkRequest> {
        self.ledger
            .user_requests()
            .map(
                |(ledger_index, turn_id, input, attachments)| SessionForkRequest {
                    session_id: self.session_id.clone(),
                    revision: self.projection.revision(),
                    ledger_index,
                    turn_id: turn_id.clone(),
                    input: input.to_owned(),
                    attachment_count: attachments.len(),
                },
            )
            .collect()
    }

    /// Fork strictly before a selected user Turn start, atomically restoring
    /// that accepted request as the child's editable, unsent input draft.
    pub fn fork_before_request(
        &mut self,
        child_session_id: SessionId,
        request: &SessionForkRequest,
    ) -> Result<(), SqliteJournalError> {
        let checkpoint_id =
            CheckpointId::new(format!("fork-request:{}", child_session_id.as_str()))
                .map_err(|error| corrupt(error.to_string()))?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        if request.session_id != self.session_id {
            return Err(SqliteJournalError::ForkRequestInvalid);
        }
        let checkpoint = capture_checkpoint(
            &transaction,
            &self.session_id,
            &self.projection,
            self.ledger.len() as u64,
            checkpoint_id,
            CheckpointPurpose::Fork,
            request.revision,
        )?;
        let Some((_, _, input, attachments)) = self
            .ledger
            .user_requests()
            .find(|(index, turn, ..)| *index == request.ledger_index && *turn == &request.turn_id)
        else {
            return Err(SqliteJournalError::ForkRequestInvalid);
        };
        let prefix = &self.ledger.entries[..request.ledger_index];
        let compacted_ledger_entries = prefix
            .iter()
            .rev()
            .find_map(|entry| match entry {
                SemanticLedgerEntry::ContextSummaryCommitted { summary } => {
                    Some(summary.covered_ledger_entries())
                }
                _ => None,
            })
            .unwrap_or(0);
        let inherited_ledger_entries = self
            .ledger
            .inherited_session_ends
            .last()
            .copied()
            .unwrap_or(0);
        let last_event_sequence = if request.ledger_index < inherited_ledger_entries {
            EventSequence(0)
        } else {
            event_sequence_before_local_ledger_entry(
                &transaction,
                &self.session_id,
                request.ledger_index - inherited_ledger_entries,
            )?
        };
        let checkpoint = checkpoint.with_history_prefix(
            request.ledger_index as u64,
            last_event_sequence,
            compacted_ledger_entries,
        );
        let selections = attachments
            .iter()
            .map(InputAttachmentSelection::from_accepted)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| SqliteJournalError::Codec {
                detail: error.to_string(),
            })?;
        insert_checkpoint(&transaction, &checkpoint)?;
        if insert_checkpoint_child(&transaction, &checkpoint, &child_session_id, None)? {
            write_input_draft(&transaction, &child_session_id, input, &selections)?;
        }
        transaction.commit().map_err(map_sqlite)?;
        Ok(())
    }

    pub fn fork_from_checkpoint(
        path: impl AsRef<Path>,
        checkpoint_id: CheckpointId,
        child_session_id: SessionId,
    ) -> Result<Self, SqliteJournalError> {
        Self::fork_from_checkpoint_with_collaboration_mode(
            path,
            checkpoint_id,
            child_session_id,
            None,
        )
    }

    /// Create the child Session for a rewind, retaining the parent's current
    /// collaboration mode for a new child while preserving an existing
    /// idempotent child as-is.
    pub fn fork_from_checkpoint_for_rewind(
        path: impl AsRef<Path>,
        checkpoint_id: CheckpointId,
        child_session_id: SessionId,
        collaboration_mode: SessionCollaborationMode,
    ) -> Result<Self, SqliteJournalError> {
        Self::fork_from_checkpoint_with_collaboration_mode(
            path,
            checkpoint_id,
            child_session_id,
            Some(collaboration_mode),
        )
    }

    fn fork_from_checkpoint_with_collaboration_mode(
        path: impl AsRef<Path>,
        checkpoint_id: CheckpointId,
        child_session_id: SessionId,
        collaboration_mode: Option<SessionCollaborationMode>,
    ) -> Result<Self, SqliteJournalError> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(SqliteJournalError::DatabaseNotFound {
                path: path.to_path_buf(),
            });
        }
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(map_sqlite)?;
        validate_database_header(&connection)?;
        configure_connection(&connection)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        validate_database_contract(&transaction)?;
        validate_foreign_keys(&transaction)?;
        let checkpoint = load_checkpoint_optional(
            &transaction,
            &checkpoint_id,
            Some(CheckpointPurpose::Rewind),
        )?
        .ok_or_else(|| SqliteJournalError::CheckpointNotFound {
            checkpoint_id: checkpoint_id.clone(),
        })?;
        insert_checkpoint_child(
            &transaction,
            &checkpoint,
            &child_session_id,
            collaboration_mode,
        )?;
        transaction.commit().map_err(map_sqlite)?;
        Self::load(connection, child_session_id, Replay::Normal)
    }

    pub fn last_event_sequence(&self) -> EventSequence {
        self.last_event_sequence
    }

    pub fn replay(&self) -> Result<ReplayedRuntimeState, ReplayError> {
        let mut replayed = replay_records(&self.initial, &self.records)?;
        replayed.ledger.clone_from(&self.ledger.entries);
        Ok(replayed)
    }

    pub fn set_commit_observer(&mut self, observer: impl FnMut(SqliteCommitStage) + 'static) {
        self.commit_observer = Some(Box::new(observer));
    }

    pub fn diagnostics(&self) -> Result<SqliteDiagnostics, SqliteJournalError> {
        let journal_mode = pragma_string(&self.connection, "journal_mode")?;
        let synchronous = pragma_i64(&self.connection, "synchronous")?;
        let foreign_keys = pragma_i64(&self.connection, "foreign_keys")? == 1;
        let busy_timeout = pragma_i64(&self.connection, "busy_timeout")?;
        let busy_timeout_ms =
            u64::try_from(busy_timeout).map_err(|_| SqliteJournalError::CorruptDatabase {
                detail: "negative SQLite busy timeout".to_owned(),
            })?;
        let database_schema_version = database_schema_version(&self.connection)?;
        Ok(SqliteDiagnostics {
            journal_mode,
            synchronous,
            foreign_keys,
            busy_timeout_ms,
            database_schema_version,
            sqlite_version: rusqlite::version().to_owned(),
            filesystem_assumption: "the database filesystem must preserve SQLite locking and fsync semantics",
        })
    }

    pub fn durable_counts(&self) -> Result<DurableCounts, SqliteJournalError> {
        Ok(DurableCounts {
            commands: count_rows(&self.connection, "runtime_commands", &self.session_id)?,
            events: count_rows(&self.connection, "execution_events", &self.session_id)?,
            ledger_entries: count_rows(&self.connection, "semantic_ledger", &self.session_id)?,
            projection_rows: count_rows(&self.connection, "runtime_projection", &self.session_id)?,
        })
    }

    pub fn bind_cas_root(&mut self, root: impl AsRef<Path>) -> Result<(), SqliteJournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let database_id = database_storage_identity(&transaction)?;
        let existing = transaction
            .query_row(
                "SELECT store_id, layout_version, digest_algorithm
                 FROM cas_store_binding WHERE singleton = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, u16>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(map_sqlite)?;
        let expected_store_id = existing.as_ref().map(|(store_id, _, _)| store_id.as_str());
        let store = CasStore::create_or_open(root.as_ref(), &database_id, expected_store_id)?;
        match existing {
            Some((store_id, layout, algorithm))
                if store_id == store.store_id()
                    && layout == crate::CAS_LAYOUT_VERSION_V1
                    && algorithm == crate::CAS_DIGEST_ALGORITHM_V1 => {}
            Some(_) => return Err(SqliteJournalError::CasStoreIdentityMismatch),
            None => {
                transaction
                    .execute(
                        "INSERT INTO cas_store_binding(
                             singleton, store_id, layout_version, digest_algorithm
                         ) VALUES (1, ?1, ?2, ?3)",
                        params![
                            store.store_id(),
                            crate::CAS_LAYOUT_VERSION_V1,
                            crate::CAS_DIGEST_ALGORITHM_V1,
                        ],
                    )
                    .map_err(map_sqlite)?;
            }
        }
        store.revalidate_namespace()?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(())
    }

    pub fn bind_workspace_root(
        &mut self,
        binding: &WorkspaceRootBindingV1,
    ) -> Result<(), SqliteJournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let existing = transaction
            .query_row(
                "SELECT identity_schema_version, root_identity
                 FROM workspace_root_bindings
                 WHERE session_id = ?1 AND workspace_id = ?2",
                params![self.session_id.as_str(), binding.workspace_id().as_str()],
                |row| Ok((row.get::<_, u16>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        match existing {
            Some((version, identity))
                if version == codepursuit_core::PLATFORM_IDENTITY_VERSION_V1
                    && identity == binding.root_identity().as_bytes() => {}
            Some(_) => return Err(SqliteJournalError::WorkspaceRootBindingMismatch),
            None => {
                transaction
                    .execute(
                        "INSERT INTO workspace_root_bindings(
                             session_id, workspace_id, identity_schema_version, root_identity
                         ) VALUES (?1, ?2, ?3, ?4)",
                        params![
                            self.session_id.as_str(),
                            binding.workspace_id().as_str(),
                            i64::from(codepursuit_core::PLATFORM_IDENTITY_VERSION_V1),
                            binding.root_identity().as_bytes(),
                        ],
                    )
                    .map_err(|error| match error {
                        rusqlite::Error::SqliteFailure(ref code, _)
                            if code.code == ErrorCode::ConstraintViolation =>
                        {
                            SqliteJournalError::WorkspaceRootBindingMismatch
                        }
                        other => map_sqlite(other),
                    })?;
            }
        }
        transaction.commit().map_err(map_sqlite)?;
        Ok(())
    }

    pub fn verify_workspace_root_binding(
        &self,
        binding: &WorkspaceRootBindingV1,
    ) -> Result<(), SqliteJournalError> {
        let existing = self
            .connection
            .query_row(
                "SELECT identity_schema_version, root_identity
                 FROM workspace_root_bindings
                 WHERE session_id = ?1 AND workspace_id = ?2",
                params![self.session_id.as_str(), binding.workspace_id().as_str()],
                |row| Ok((row.get::<_, u16>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        match existing {
            Some((version, identity))
                if version == codepursuit_core::PLATFORM_IDENTITY_VERSION_V1
                    && identity == binding.root_identity().as_bytes() =>
            {
                Ok(())
            }
            Some(_) => Err(SqliteJournalError::WorkspaceRootBindingMismatch),
            None => Err(SqliteJournalError::WorkspaceRootBindingRequired {
                workspace_id: binding.workspace_id().clone(),
            }),
        }
    }

    pub fn refresh(&mut self) -> Result<(), SqliteJournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        let (current_revision, _) = projection_cursor(&transaction, &self.session_id)?;
        if current_revision == self.projection.revision() {
            transaction.commit().map_err(map_sqlite)?;
            return Ok(());
        }
        validate_database_contract(&transaction)?;
        validate_foreign_keys(&transaction)?;
        load_workspace_bindings(&transaction, &self.session_id)?;
        let loaded = load_database_state(&transaction, &self.initial)?;
        transaction.commit().map_err(map_sqlite)?;
        self.install_loaded(loaded);
        Ok(())
    }

    pub fn managed_mutation_phase(
        &self,
        mutation_id: &WorkspaceMutationId,
    ) -> Option<codepursuit_core::ManagedMutationPhase> {
        self.projection.managed_mutation_phase(mutation_id)
    }

    pub fn managed_mutation_status(
        &self,
        mutation_id: &WorkspaceMutationId,
    ) -> Option<codepursuit_core::ManagedMutationStatus> {
        self.projection.managed_mutation_status(mutation_id)
    }

    pub fn read_cas_blob(
        &self,
        cas_root: impl AsRef<Path>,
        reference: &CasBlobReferenceV1,
    ) -> Result<Vec<u8>, SqliteJournalError> {
        let store = open_bound_cas_store(&self.connection, cas_root.as_ref())?;
        let bytes = store.read_reference(reference)?;
        store.revalidate_namespace()?;
        Ok(bytes)
    }

    pub fn publish_input_attachment(
        &self,
        cas_root: impl AsRef<Path>,
        input: &crate::MutationBlobInput,
    ) -> Result<CasBlobReferenceV1, SqliteJournalError> {
        let store = open_bound_cas_store(&self.connection, cas_root.as_ref())?;
        let reference = store.publish(BlobRole::Attachment, input, &mut |_| {})?;
        store.revalidate_namespace()?;
        Ok(reference)
    }

    pub fn attachment_reader(
        &self,
        cas_root: impl AsRef<Path>,
    ) -> Result<Option<Arc<dyn ContextAttachmentReader>>, SqliteJournalError> {
        let binding = self
            .connection
            .query_row(
                "SELECT store_id, layout_version, digest_algorithm
                 FROM cas_store_binding WHERE singleton = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, u16>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(map_sqlite)?;
        let Some((store_id, layout, algorithm)) = binding else {
            return Ok(None);
        };
        if layout != crate::CAS_LAYOUT_VERSION_V1 || algorithm != crate::CAS_DIGEST_ALGORITHM_V1 {
            return Err(SqliteJournalError::CasStoreIdentityMismatch);
        }
        codepursuit_core::Sha256Digest::from_lower_hex(&store_id)
            .map_err(|_| SqliteJournalError::CasStoreIdentityMismatch)?;
        let database_id = database_storage_identity(&self.connection)?;
        Ok(Some(Arc::new(CasAttachmentReader {
            root_path: cas_root.as_ref().to_path_buf(),
            database_id,
            store_id,
        })))
    }

    /// Return a cloneable handle that owns the bound CAS identity and opens a
    /// separate read-only SQLite connection for each lookup. The journal's
    /// owner connection is never shared with worker threads.
    pub fn tool_output_store(
        &self,
        cas_root: impl AsRef<Path>,
    ) -> Result<ToolOutputStore, SqliteJournalError> {
        let binding = self
            .connection
            .query_row(
                "SELECT store_id, layout_version, digest_algorithm
                 FROM cas_store_binding WHERE singleton = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, u16>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(map_sqlite)?
            .ok_or(SqliteJournalError::CasStoreNotBound)?;
        let (store_id, layout, algorithm) = binding;
        if layout != crate::CAS_LAYOUT_VERSION_V1 || algorithm != crate::CAS_DIGEST_ALGORITHM_V1 {
            return Err(SqliteJournalError::CasStoreIdentityMismatch);
        }
        codepursuit_core::Sha256Digest::from_lower_hex(&store_id)
            .map_err(|_| SqliteJournalError::CasStoreIdentityMismatch)?;
        let root_path = cas_root.as_ref().to_path_buf();
        let database_id = database_storage_identity(&self.connection)?;
        let store = CasStore::create_or_open(&root_path, &database_id, Some(&store_id))?;
        store.revalidate_namespace()?;
        Ok(ToolOutputStore {
            database_path: database_path(&self.connection)?,
            root_path,
            database_id,
            store_id,
            session_id: self.session_id.clone(),
            ancestor_event_sequences: ancestor_tool_output_event_sequences(
                &self.connection,
                self.lineage.clone(),
            )?,
            web_source_cache: Arc::default(),
            mcp_result_cache: Arc::default(),
        })
    }

    pub fn prepare_background_process_task(
        &mut self,
        spec: &BackgroundProcessTaskSpec,
    ) -> Result<BackgroundProcessTask, SqliteJournalError> {
        if spec.timeout_ms > MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS {
            return Err(SqliteJournalError::BackgroundTaskConflict {
                task_id: spec.task_id.clone(),
                detail: "timeout is outside the background process contract".to_owned(),
            });
        }
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let active: i64 = transaction
            .query_row(
                "SELECT count(*) FROM background_process_tasks
                 WHERE session_id = ?1
                   AND state IN ('starting', 'running', 'stop_requested')",
                [self.session_id.as_str()],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
        if usize::try_from(active).unwrap_or(MAX_BACKGROUND_PROCESS_TASKS + 1)
            >= MAX_BACKGROUND_PROCESS_TASKS
        {
            return Err(SqliteJournalError::BackgroundTaskCapacity {
                maximum: MAX_BACKGROUND_PROCESS_TASKS,
            });
        }
        let inserted = transaction.execute(
            "INSERT INTO background_process_tasks(
                 session_id, task_id, turn_id, attempt_id,
                 tool_call_id, effect_id, intent_digest, program, cwd,
                 sandbox_level, filesystem_scope, network_scope, timeout_ms,
                 state, ready, terminal_json,
                 created_at_milliseconds, updated_at_milliseconds
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                       ?11, ?12, ?13, 'starting', 0, NULL, ?14, ?14)",
            params![
                self.session_id.as_str(),
                spec.task_id,
                spec.turn_id,
                spec.attempt_id,
                spec.tool_call_id,
                spec.effect_id,
                spec.intent_digest,
                spec.program,
                spec.cwd,
                spec.sandbox_level,
                spec.filesystem_scope,
                spec.network_scope,
                to_sqlite_u64(spec.timeout_ms, "background process timeout")?,
                now,
            ],
        );
        match inserted {
            Ok(1) => {}
            Ok(_) => unreachable!("background process task insert affects one row"),
            Err(rusqlite::Error::SqliteFailure(ref code, _))
                if code.code == ErrorCode::ConstraintViolation =>
            {
                return Err(SqliteJournalError::BackgroundTaskConflict {
                    task_id: spec.task_id.clone(),
                    detail: "task or effect identity is already bound".to_owned(),
                });
            }
            Err(error) => return Err(map_sqlite(error)),
        }
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::BackgroundTaskCommitOutcomeUnknown {
                task_id: spec.task_id.clone(),
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        self.background_process_task(&spec.task_id)
    }

    pub fn prepare_background_research_task(
        &mut self,
        spec: &BackgroundResearchTaskSpec,
    ) -> Result<BackgroundResearchTask, SqliteJournalError> {
        if spec.objective.trim().is_empty() || spec.objective.len() > 8 * 1024 {
            return Err(SqliteJournalError::BackgroundResearchTaskConflict {
                task_id: spec.task_id.clone(),
                detail: "objective is outside the bounded research contract".to_owned(),
            });
        }
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let active: i64 = transaction
            .query_row(
                "SELECT count(*) FROM background_research_tasks
                 WHERE session_id = ?1 AND state IN ('running', 'stop_requested')",
                [self.session_id.as_str()],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
        if usize::try_from(active).unwrap_or(MAX_BACKGROUND_RESEARCH_TASKS + 1)
            >= MAX_BACKGROUND_RESEARCH_TASKS
        {
            return Err(SqliteJournalError::BackgroundResearchTaskCapacity {
                maximum: MAX_BACKGROUND_RESEARCH_TASKS,
            });
        }
        let inserted = transaction.execute(
            "INSERT INTO background_research_tasks(
                 session_id, task_id, child_session_id, turn_id, attempt_id,
                 tool_call_id, effect_id, intent_digest, objective, model, effort,
                 state, terminal_json, created_at_milliseconds, updated_at_milliseconds
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                       'running', NULL, ?12, ?12)",
            params![
                self.session_id.as_str(),
                spec.task_id,
                spec.child_session_id,
                spec.turn_id,
                spec.attempt_id,
                spec.tool_call_id,
                spec.effect_id,
                spec.intent_digest,
                spec.objective,
                spec.model,
                spec.effort,
                now,
            ],
        );
        match inserted {
            Ok(1) => {}
            Ok(_) => unreachable!("background research task insert affects one row"),
            Err(rusqlite::Error::SqliteFailure(ref code, _))
                if code.code == ErrorCode::ConstraintViolation =>
            {
                return Err(SqliteJournalError::BackgroundResearchTaskConflict {
                    task_id: spec.task_id.clone(),
                    detail: "task, unresolved child, or effect identity is already bound"
                        .to_owned(),
                });
            }
            Err(error) => return Err(map_sqlite(error)),
        }
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::BackgroundResearchTaskCommitOutcomeUnknown {
                task_id: spec.task_id.clone(),
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        self.background_research_task(&spec.task_id)
            .map_err(
                |error| SqliteJournalError::BackgroundResearchTaskCommitOutcomeUnknown {
                    task_id: spec.task_id.clone(),
                    detail: format!("committed task could not be read: {error}"),
                },
            )
    }

    pub fn background_research_task(
        &self,
        task_id: &str,
    ) -> Result<BackgroundResearchTask, SqliteJournalError> {
        let row = self
            .connection
            .query_row(
                "SELECT child_session_id, turn_id, attempt_id, tool_call_id, effect_id,
                    intent_digest, objective, model, effort, state, terminal_json,
                    created_at_milliseconds, updated_at_milliseconds
             FROM background_research_tasks
             WHERE session_id = ?1 AND task_id = ?2",
                params![self.session_id.as_str(), task_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, String>(9)?,
                        row.get::<_, Option<String>>(10)?,
                        row.get::<_, i64>(11)?,
                        row.get::<_, i64>(12)?,
                    ))
                },
            )
            .optional()
            .map_err(map_sqlite)?
            .ok_or_else(|| SqliteJournalError::BackgroundResearchTaskNotFound {
                task_id: task_id.to_owned(),
            })?;
        Ok(BackgroundResearchTask {
            task_id: task_id.to_owned(),
            child_session_id: row.0,
            turn_id: row.1,
            attempt_id: row.2,
            tool_call_id: row.3,
            effect_id: row.4,
            intent_digest: row.5,
            objective: row.6,
            model: row.7,
            effort: row.8,
            state: BackgroundResearchTaskState::from_str(&row.9)?,
            terminal_json: row.10,
            created_at_milliseconds: row.11,
            updated_at_milliseconds: row.12,
        })
    }

    pub fn list_background_research_tasks(
        &self,
    ) -> Result<Vec<BackgroundResearchTask>, SqliteJournalError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT task_id FROM background_research_tasks
             WHERE session_id = ?1 ORDER BY created_at_milliseconds, task_id",
            )
            .map_err(map_sqlite)?;
        let ids = statement
            .query_map([self.session_id.as_str()], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        ids.into_iter()
            .map(|task_id| self.background_research_task(&task_id))
            .collect()
    }

    pub fn mark_background_research_task_stop_requested(
        &mut self,
        task_id: &str,
    ) -> Result<BackgroundResearchTask, SqliteJournalError> {
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let changed = transaction.execute(
            "UPDATE background_research_tasks SET state = 'stop_requested', updated_at_milliseconds = ?3
             WHERE session_id = ?1 AND task_id = ?2 AND state = 'running'",
            params![self.session_id.as_str(), task_id, now],
        ).map_err(map_sqlite)?;
        if changed == 0 {
            drop(transaction);
            return self.background_research_task(task_id);
        }
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::BackgroundResearchTaskCommitOutcomeUnknown {
                task_id: task_id.to_owned(),
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        self.background_research_task(task_id)
    }

    pub fn record_background_research_task_terminal(
        &mut self,
        task_id: &str,
        state: BackgroundResearchTaskState,
        terminal_json: &str,
    ) -> Result<BackgroundResearchTask, SqliteJournalError> {
        if !state.is_terminal() {
            return Err(SqliteJournalError::BackgroundResearchTaskConflict {
                task_id: task_id.to_owned(),
                detail: "terminal state is required".to_owned(),
            });
        }
        if terminal_json.len() > 64 * 1024 {
            return Err(SqliteJournalError::BackgroundResearchTaskConflict {
                task_id: task_id.to_owned(),
                detail: "terminal evidence exceeds 64 KiB".to_owned(),
            });
        }
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let existing: Option<(String, Option<String>)> = transaction.query_row(
            "SELECT state, terminal_json FROM background_research_tasks WHERE session_id = ?1 AND task_id = ?2",
            params![self.session_id.as_str(), task_id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(map_sqlite)?;
        let Some((current, current_terminal)) = existing else {
            return Err(SqliteJournalError::BackgroundResearchTaskNotFound {
                task_id: task_id.to_owned(),
            });
        };
        let target = state.as_str();
        if BackgroundResearchTaskState::from_str(&current)?.is_terminal() {
            if current == target && current_terminal.as_deref() == Some(terminal_json) {
                drop(transaction);
                return self.background_research_task(task_id);
            }
            return Err(SqliteJournalError::BackgroundResearchTaskConflict {
                task_id: task_id.to_owned(),
                detail: "task already has a different terminal fact".to_owned(),
            });
        }
        transaction.execute(
            "UPDATE background_research_tasks SET state = ?3, terminal_json = ?4, updated_at_milliseconds = ?5
             WHERE session_id = ?1 AND task_id = ?2",
            params![self.session_id.as_str(), task_id, target, terminal_json, now],
        ).map_err(map_sqlite)?;
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::BackgroundResearchTaskCommitOutcomeUnknown {
                task_id: task_id.to_owned(),
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        self.background_research_task(task_id)
    }

    pub fn mark_nonterminal_background_research_tasks_unknown(
        &mut self,
        reason: &str,
    ) -> Result<(), SqliteJournalError> {
        let now = background_timestamp_milliseconds()?;
        let rows = self
            .connection
            .execute(
                "UPDATE background_research_tasks SET state = 'outcome_unknown',
                 terminal_json = json_object('state', 'outcome_unknown', 'reason', ?2),
                 updated_at_milliseconds = ?3
             WHERE session_id = ?1 AND state IN ('running', 'stop_requested')",
                params![self.session_id.as_str(), reason, now],
            )
            .map_err(map_sqlite)?;
        let _ = rows;
        Ok(())
    }

    pub fn background_process_task(
        &self,
        task_id: &str,
    ) -> Result<BackgroundProcessTask, SqliteJournalError> {
        let row = self
            .connection
            .query_row(
                "SELECT task_id, turn_id, attempt_id,
                        tool_call_id, effect_id, intent_digest, program, cwd,
                        sandbox_level, filesystem_scope, network_scope, timeout_ms,
                        state, ready, terminal_json,
                        created_at_milliseconds, updated_at_milliseconds
                 FROM background_process_tasks
                 WHERE session_id = ?1 AND task_id = ?2",
                params![self.session_id.as_str(), task_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                        row.get::<_, String>(10)?,
                        row.get::<_, i64>(11)?,
                        row.get::<_, String>(12)?,
                        row.get::<_, i64>(13)?,
                        row.get::<_, Option<String>>(14)?,
                        row.get::<_, i64>(15)?,
                        row.get::<_, i64>(16)?,
                    ))
                },
            )
            .optional()
            .map_err(map_sqlite)?
            .ok_or_else(|| SqliteJournalError::BackgroundTaskNotFound {
                task_id: task_id.to_owned(),
            })?;
        let (
            task_id,
            turn_id,
            attempt_id,
            tool_call_id,
            effect_id,
            intent_digest,
            program,
            cwd,
            sandbox_level,
            filesystem_scope,
            network_scope,
            timeout_ms,
            state,
            ready,
            terminal_json,
            created_at_milliseconds,
            updated_at_milliseconds,
        ) = row;
        Ok(BackgroundProcessTask {
            task_id,
            turn_id,
            attempt_id,
            tool_call_id,
            effect_id,
            intent_digest,
            program,
            cwd,
            sandbox_level,
            filesystem_scope,
            network_scope,
            timeout_ms: from_sqlite_u64(timeout_ms, "background process timeout")?,
            state: BackgroundProcessTaskState::from_str(&state)?,
            ready: ready != 0,
            terminal_json,
            created_at_milliseconds,
            updated_at_milliseconds,
        })
    }

    pub fn list_background_process_tasks(
        &self,
    ) -> Result<Vec<BackgroundProcessTask>, SqliteJournalError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT task_id FROM background_process_tasks
             WHERE session_id = ?1 ORDER BY created_at_milliseconds, task_id",
            )
            .map_err(map_sqlite)?;
        let ids = statement
            .query_map([self.session_id.as_str()], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        ids.into_iter()
            .map(|task_id| self.background_process_task(&task_id))
            .collect()
    }

    pub fn has_unknown_background_process_tasks(&self) -> Result<bool, SqliteJournalError> {
        let exists: i64 = self
            .connection
            .query_row(
                "SELECT EXISTS(
                     SELECT 1
                     FROM background_process_tasks
                     WHERE session_id = ?1 AND state = 'outcome_unknown'
                 )",
                [self.session_id.as_str()],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
        Ok(exists != 0)
    }

    pub fn mark_background_process_task_ready(
        &mut self,
        task_id: &str,
    ) -> Result<BackgroundProcessTask, SqliteJournalError> {
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        // An interrupt can request a stop during the launcher's initial wait.
        // Record readiness once while keeping that stop visible until reap.
        let changed = transaction
            .execute(
                "UPDATE background_process_tasks
                 SET state = CASE WHEN state = 'starting' THEN 'running' ELSE state END,
                     ready = 1, updated_at_milliseconds = ?3
                 WHERE session_id = ?1 AND task_id = ?2 AND ready = 0
                   AND state IN ('starting', 'stop_requested')",
                params![self.session_id.as_str(), task_id, now],
            )
            .map_err(map_sqlite)?;
        if changed != 1 {
            return Err(SqliteJournalError::BackgroundTaskConflict {
                task_id: task_id.to_owned(),
                detail: "task is no longer awaiting launch readiness".to_owned(),
            });
        }
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::BackgroundTaskCommitOutcomeUnknown {
                task_id: task_id.to_owned(),
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        self.background_process_task(task_id)
    }

    pub fn mark_background_process_task_stop_requested(
        &mut self,
        task_id: &str,
    ) -> Result<BackgroundProcessTask, SqliteJournalError> {
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let changed = transaction
            .execute(
                "UPDATE background_process_tasks
                 SET state = 'stop_requested',
                     updated_at_milliseconds = ?3
                 WHERE session_id = ?1 AND task_id = ?2
                   AND state IN ('starting', 'running')",
                params![self.session_id.as_str(), task_id, now],
            )
            .map_err(map_sqlite)?;
        if changed != 1 {
            drop(transaction);
            let task = self.background_process_task(task_id)?;
            return Ok(task);
        }
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::BackgroundTaskCommitOutcomeUnknown {
                task_id: task_id.to_owned(),
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        self.background_process_task(task_id)
    }

    pub fn record_background_process_task_terminal(
        &mut self,
        task_id: &str,
        state: BackgroundProcessTaskState,
        terminal_json: Option<&str>,
        output_references: &[ToolOutputReference],
    ) -> Result<BackgroundProcessTask, SqliteJournalError> {
        if !state.is_terminal() {
            return Err(SqliteJournalError::BackgroundTaskConflict {
                task_id: task_id.to_owned(),
                detail: "terminal recording requires a terminal task state".to_owned(),
            });
        }
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let existing: Option<String> = transaction
            .query_row(
                "SELECT state FROM background_process_tasks
                 WHERE session_id = ?1 AND task_id = ?2",
                params![self.session_id.as_str(), task_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        let Some(existing_state) = existing else {
            return Err(SqliteJournalError::BackgroundTaskNotFound {
                task_id: task_id.to_owned(),
            });
        };
        if let Ok(existing_state) = BackgroundProcessTaskState::from_str(&existing_state)
            && existing_state.is_terminal()
        {
            notify(observer, SqliteCommitStage::BeforeCommit);
            transaction.commit().map_err(|error| {
                SqliteJournalError::BackgroundTaskCommitOutcomeUnknown {
                    task_id: task_id.to_owned(),
                    detail: error.to_string(),
                }
            })?;
            notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
            return self.background_process_task(task_id);
        }
        for reference in output_references {
            let digest = Sha256Digest::from_lower_hex(&reference.digest).map_err(|_| {
                SqliteJournalError::ToolOutputReferenceInvalid {
                    detail: "background task output digest is not lowercase SHA-256".to_owned(),
                }
            })?;
            let blob = CasBlobReferenceV1::new(
                digest,
                reference.stored_bytes,
                "text/plain",
                CasSensitivity::Workspace,
            )
            .map_err(|error| SqliteJournalError::ToolOutputReferenceInvalid {
                detail: error.to_string(),
            })?;
            insert_cas_blob(&transaction, &blob)?;
            transaction
                .execute(
                    "INSERT INTO background_process_task_output(
                         session_id, task_id, stream, digest_algorithm, digest,
                         size_bytes, head_bytes, unavailable_bytes, media_type, sensitivity
                     ) VALUES (?1, ?2, ?3, 'sha256', ?4, ?5, ?6, ?7, 'text/plain', 'workspace')
                     ON CONFLICT(session_id, task_id, stream) DO UPDATE SET
                         digest_algorithm = excluded.digest_algorithm,
                         digest = excluded.digest,
                         size_bytes = excluded.size_bytes,
                         head_bytes = excluded.head_bytes,
                         unavailable_bytes = excluded.unavailable_bytes",
                    params![
                        self.session_id.as_str(),
                        task_id,
                        reference.stream.as_str(),
                        blob.digest().to_lower_hex(),
                        to_sqlite_u64(blob.size_bytes(), "background task output size")?,
                        to_sqlite_u64(reference.head_bytes, "background task output head size")?,
                        to_sqlite_u64(
                            reference.unavailable_bytes,
                            "background task output unavailable size"
                        )?,
                    ],
                )
                .map_err(map_sqlite)?;
        }
        transaction
            .execute(
                "UPDATE background_process_tasks
                 SET state = ?3, terminal_json = ?4,
                     updated_at_milliseconds = ?5
                 WHERE session_id = ?1 AND task_id = ?2",
                params![
                    self.session_id.as_str(),
                    task_id,
                    state.as_str(),
                    terminal_json,
                    now
                ],
            )
            .map_err(map_sqlite)?;
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::BackgroundTaskCommitOutcomeUnknown {
                task_id: task_id.to_owned(),
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        self.background_process_task(task_id)
    }

    pub fn mark_nonterminal_background_process_tasks_unknown(
        &mut self,
        reason: &str,
    ) -> Result<usize, SqliteJournalError> {
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let terminal_json = serde_json::json!({
            "state": "outcome_unknown",
            "reason": reason,
        })
        .to_string();
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let changed = transaction
            .execute(
                "UPDATE background_process_tasks
                 SET state = 'outcome_unknown', terminal_json = ?2,
                     updated_at_milliseconds = ?3
                 WHERE session_id = ?1
                   AND state IN ('starting', 'running', 'stop_requested')",
                params![self.session_id.as_str(), terminal_json, now],
            )
            .map_err(map_sqlite)?;
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction.commit().map_err(|error| {
            SqliteJournalError::BackgroundTaskCommitOutcomeUnknown {
                task_id: "session-reopen".to_owned(),
                detail: error.to_string(),
            }
        })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        Ok(changed)
    }

    pub fn prepare_managed_mutation(
        &mut self,
        cas_root: impl AsRef<Path>,
        command_id: CommandId,
        expected_revision: Revision,
        request: &PrepareMutationRequest,
    ) -> Result<PrepareMutationOutcome, SqliteJournalError> {
        self.prepare_managed_mutation_with_observer(
            cas_root,
            command_id,
            expected_revision,
            request,
            None,
        )
    }

    pub fn record_managed_mutation_applied(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        mutation_id: WorkspaceMutationId,
        binding: &WorkspaceRootBindingV1,
    ) -> Result<JournalCommit, SqliteJournalError> {
        self.commit_managed_mutation_transition(
            command_id,
            expected_revision,
            mutation_id,
            ManagedMutationTransition::Applied,
            binding,
        )
    }

    pub fn finalize_managed_mutation(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        mutation_id: WorkspaceMutationId,
        binding: &WorkspaceRootBindingV1,
    ) -> Result<JournalCommit, SqliteJournalError> {
        self.commit_managed_mutation_transition(
            command_id,
            expected_revision,
            mutation_id,
            ManagedMutationTransition::Finalized,
            binding,
        )
    }

    pub fn record_managed_mutation_conflict(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        mutation_id: WorkspaceMutationId,
        binding: &WorkspaceRootBindingV1,
        reason: ManagedMutationConflictReason,
    ) -> Result<JournalCommit, SqliteJournalError> {
        self.commit_managed_mutation_transition(
            command_id,
            expected_revision,
            mutation_id,
            ManagedMutationTransition::Conflict(reason),
            binding,
        )
    }

    pub fn require_managed_mutation_recovery(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        mutation_id: WorkspaceMutationId,
        binding: &WorkspaceRootBindingV1,
        reason: ManagedMutationRecoveryReason,
    ) -> Result<JournalCommit, SqliteJournalError> {
        self.commit_managed_mutation_transition(
            command_id,
            expected_revision,
            mutation_id,
            ManagedMutationTransition::RecoveryRequired(reason),
            binding,
        )
    }

    fn commit_managed_mutation_transition(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        mutation_id: WorkspaceMutationId,
        transition: ManagedMutationTransition,
        binding: &WorkspaceRootBindingV1,
    ) -> Result<JournalCommit, SqliteJournalError> {
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let expected_event = match transition {
            ManagedMutationTransition::Applied => {
                codepursuit_core::ReducerEvent::WorkspaceMutationApplied {
                    mutation_id: mutation_id.clone(),
                }
            }
            ManagedMutationTransition::Finalized => {
                codepursuit_core::ReducerEvent::WorkspaceMutationFinalized {
                    mutation_id: mutation_id.clone(),
                }
            }
            ManagedMutationTransition::Conflict(reason) => {
                codepursuit_core::ReducerEvent::WorkspaceMutationConflictRecorded {
                    mutation_id: mutation_id.clone(),
                    reason,
                }
            }
            ManagedMutationTransition::RecoveryRequired(reason) => {
                codepursuit_core::ReducerEvent::WorkspaceMutationRecoveryRequired {
                    mutation_id: mutation_id.clone(),
                    reason,
                }
            }
        };
        let command_exists = transaction
            .query_row(
                "SELECT 1 FROM runtime_commands WHERE session_id = ?1 AND command_id = ?2",
                params![self.session_id.as_str(), command_id.as_str()],
                |_| Ok(()),
            )
            .optional()
            .map_err(map_sqlite)?
            .is_some();
        if command_exists {
            let authoritative = load_database_state(&transaction, &self.initial)?;
            let existing = authoritative
                .records
                .iter()
                .find(|record| record.command_id() == &command_id)
                .ok_or_else(|| corrupt("command identity has no recoverable transaction"))?;
            if existing.base_revision() == expected_revision
                && existing.events().len() == 1
                && existing.ledger().is_empty()
                && existing.events()[0].event() == &expected_event
            {
                let record = authoritative
                    .projection
                    .managed_mutations()
                    .iter()
                    .find(|record| record.mutation_id() == &mutation_id)
                    .ok_or_else(|| SqliteJournalError::MutationStateCorrupt {
                        detail: format!(
                            "managed mutation {} is not Prepared",
                            mutation_id.as_str()
                        ),
                    })?;
                if record.workspace_id() != binding.workspace_id() {
                    return Err(SqliteJournalError::WorkspaceRootBindingMismatch);
                }
                require_exact_workspace_binding(&transaction, &self.session_id, binding)?;
                transaction.commit().map_err(map_sqlite)?;
                self.install_loaded(authoritative);
                return Ok(JournalCommit::AlreadyCommitted);
            }
            return Err(SqliteJournalError::CommandIdConflict { command_id });
        }
        let (current_revision, last_sequence) = projection_cursor(&transaction, &self.session_id)?;
        if current_revision != expected_revision {
            return Err(SqliteJournalError::RevisionConflict {
                expected: expected_revision,
                current: current_revision,
            });
        }
        if self.projection.revision() != expected_revision {
            return Err(SqliteJournalError::RevisionConflict {
                expected: expected_revision,
                current: self.projection.revision(),
            });
        }
        let record = self
            .projection
            .managed_mutations()
            .iter()
            .find(|record| record.mutation_id() == &mutation_id)
            .cloned()
            .ok_or_else(|| SqliteJournalError::MutationStateCorrupt {
                detail: format!("managed mutation {} is not Prepared", mutation_id.as_str()),
            })?;
        if record.workspace_id() != binding.workspace_id() {
            return Err(SqliteJournalError::WorkspaceRootBindingMismatch);
        }
        require_exact_workspace_binding(&transaction, &self.session_id, binding)?;
        let action = match transition {
            ManagedMutationTransition::Applied => ReducerAction::RecordWorkspaceMutationApplied {
                mutation_id: mutation_id.clone(),
            },
            ManagedMutationTransition::Finalized => ReducerAction::FinalizeWorkspaceMutation {
                mutation_id: mutation_id.clone(),
            },
            ManagedMutationTransition::Conflict(reason) => {
                ReducerAction::RecordWorkspaceMutationConflict {
                    mutation_id: mutation_id.clone(),
                    reason,
                }
            }
            ManagedMutationTransition::RecoveryRequired(reason) => {
                ReducerAction::RequireWorkspaceMutationRecovery {
                    mutation_id: mutation_id.clone(),
                    reason,
                }
            }
        };
        let reduction = reduce(
            &self.projection,
            ReducerCommand {
                expected_revision,
                action,
            },
        )
        .map_err(|error| SqliteJournalError::MutationPrecondition {
            detail: error.to_string(),
        })?;
        let staged_transaction = build_transaction_from_projection(
            &self.projection,
            last_sequence,
            &command_id,
            expected_revision,
            &reduction,
            Vec::new(),
        )?;
        let next_projection = reduction.into_state();
        insert_command(&transaction, &self.session_id, &staged_transaction, None)?;
        insert_events(&transaction, &staged_transaction)?;
        let event_id = staged_transaction
            .events()
            .last()
            .expect("managed mutation phase reduction has one event")
            .event_id();
        let phase = match transition {
            ManagedMutationTransition::Applied => {
                Some(codepursuit_core::ManagedMutationPhase::Applied)
            }
            ManagedMutationTransition::Finalized => {
                Some(codepursuit_core::ManagedMutationPhase::Finalized)
            }
            ManagedMutationTransition::Conflict(_)
            | ManagedMutationTransition::RecoveryRequired(_) => None,
        };
        if let Some(phase) = phase {
            insert_mutation_phase_transition(
                &transaction,
                &self.session_id,
                &mutation_id,
                &command_id,
                event_id,
                phase,
            )?;
        }
        update_projection_cursor(
            &transaction,
            &self.session_id,
            expected_revision,
            staged_transaction.next_revision(),
            staged_transaction
                .events()
                .last()
                .expect("managed mutation phase reduction has one event")
                .sequence(),
        )?;
        notify(observer, SqliteCommitStage::BeforeCommit);
        if let Err(error) = transaction.commit() {
            return Err(SqliteJournalError::MutationPhaseOutcomeUnknown {
                command_id,
                mutation_id,
                detail: error.to_string(),
            });
        }
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
        self.records.push(staged_transaction.clone());
        self.projection = next_projection;
        self.last_event_sequence = staged_transaction
            .events()
            .last()
            .expect("managed mutation phase reduction has one event")
            .sequence();
        Ok(JournalCommit::Committed)
    }

    pub fn prepare_managed_mutation_with_observer(
        &mut self,
        cas_root: impl AsRef<Path>,
        command_id: CommandId,
        expected_revision: Revision,
        request: &PrepareMutationRequest,
        mut observer: Option<&mut dyn FnMut(MutationPrepareStage)>,
    ) -> Result<PrepareMutationOutcome, SqliteJournalError> {
        let store = open_bound_cas_store(&self.connection, cas_root.as_ref())?;

        let preflight = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        if command_exists(&preflight, &self.session_id, &command_id)? {
            let authoritative = load_database_state(&preflight, &self.initial)?;
            let outcome = exact_prepare_outcome(
                &preflight,
                &authoritative,
                &command_id,
                expected_revision,
                request,
                &store,
            )?;
            preflight.commit().map_err(map_sqlite)?;
            self.install_loaded(authoritative);
            return Ok(outcome);
        }
        let (current_revision, _) = projection_cursor(&preflight, &self.session_id)?;
        require_current_projection(&self.projection, expected_revision, current_revision)?;
        prepare_reduction(&preflight, &self.projection, expected_revision, request)?;
        require_workspace_binding(
            &preflight,
            &self.session_id,
            request.record().workspace_id(),
        )?;
        preflight.commit().map_err(map_sqlite)?;

        for (role, blob) in request.blobs() {
            let mut forward =
                |stage| notify_mutation(&mut observer, MutationPrepareStage::Cas(stage));
            let published = store.publish(role, blob, &mut forward)?;
            let expected = match role {
                BlobRole::Proposed => request.record().proposed(),
                BlobRole::Backup => request.record().backup(),
                BlobRole::Attachment => None,
                BlobRole::ToolOutput => None,
            }
            .expect("request blob roles and record references are constructed together");
            if &published != expected {
                return Err(SqliteJournalError::MutationStateCorrupt {
                    detail: format!(
                        "published {} reference differs from prepared record",
                        role.as_str()
                    ),
                });
            }
        }
        store.revalidate_namespace()?;

        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        notify_mutation(
            &mut observer,
            MutationPrepareStage::DatabaseTransactionStarted,
        );
        if command_exists(&transaction, &self.session_id, &command_id)? {
            let authoritative = load_database_state(&transaction, &self.initial)?;
            let outcome = exact_prepare_outcome(
                &transaction,
                &authoritative,
                &command_id,
                expected_revision,
                request,
                &store,
            )?;
            drop(transaction);
            self.install_loaded(authoritative);
            return Ok(outcome);
        }
        require_workspace_binding(
            &transaction,
            &self.session_id,
            request.record().workspace_id(),
        )?;
        let (current_revision, last_sequence) = projection_cursor(&transaction, &self.session_id)?;
        require_current_projection(&self.projection, expected_revision, current_revision)?;
        let reduction =
            prepare_reduction(&transaction, &self.projection, expected_revision, request)?;
        let staged_transaction = build_transaction_from_projection(
            &self.projection,
            last_sequence,
            &command_id,
            expected_revision,
            &reduction,
            Vec::new(),
        )?;
        let next_projection = reduction.into_state();

        insert_command(&transaction, &self.session_id, &staged_transaction, None)?;
        insert_events(&transaction, &staged_transaction)?;
        for (_, reference) in mutation_references(request.record()) {
            insert_cas_blob(&transaction, reference)?;
        }
        insert_managed_mutation(
            &transaction,
            &self.session_id,
            &command_id,
            request.record(),
        )?;
        for (role, reference) in mutation_references(request.record()) {
            insert_mutation_reference(
                &transaction,
                &self.session_id,
                request.record().mutation_id(),
                role,
                reference,
            )?;
        }
        let event_id = staged_transaction
            .events()
            .last()
            .expect("a mutation reduction contains one event")
            .event_id();
        insert_mutation_phase(
            &transaction,
            &self.session_id,
            request.record().mutation_id(),
            &command_id,
            event_id,
        )?;
        update_projection_cursor(
            &transaction,
            &self.session_id,
            expected_revision,
            staged_transaction.next_revision(),
            staged_transaction
                .events()
                .last()
                .expect("a mutation reduction contains one event")
                .sequence(),
        )?;
        notify_mutation(&mut observer, MutationPrepareStage::BeforeDatabaseCommit);
        // The observer models a crash or namespace change at the last boundary.
        // Revalidate after it so no callback (and no earlier race window) can
        // move the bound CAS namespace and still let references commit.
        store.revalidate_namespace()?;
        if let Err(error) = transaction.commit() {
            return Err(SqliteJournalError::MutationPrepareOutcomeUnknown {
                command_id,
                mutation_id: request.record().mutation_id().clone(),
                detail: error.to_string(),
            });
        }
        notify_mutation(
            &mut observer,
            MutationPrepareStage::AfterDatabaseCommitBeforeAcknowledge,
        );
        self.records.push(staged_transaction.clone());
        self.projection = next_projection;
        self.last_event_sequence = staged_transaction
            .events()
            .last()
            .expect("a mutation reduction contains one event")
            .sequence();
        Ok(PrepareMutationOutcome::Prepared(request.record().clone()))
    }

    pub fn startup_recovery_report(
        &self,
        cas_root: impl AsRef<Path>,
    ) -> Result<StartupRecoveryReport, SqliteJournalError> {
        let snapshot = self
            .connection
            .unchecked_transaction()
            .map_err(map_sqlite)?;
        validate_database_contract(&snapshot)?;
        validate_foreign_keys(&snapshot)?;
        let authoritative = load_database_state(&snapshot, &self.initial)?;
        let store = open_bound_cas_store(&snapshot, cas_root.as_ref())?;
        validate_material_references(&snapshot, &self.session_id, &store)?;
        let mut report = StartupRecoveryReport::default();
        let mut referenced = std::collections::BTreeSet::new();
        for mutation in authoritative.projection.managed_mutations() {
            let status = authoritative
                .projection
                .managed_mutation_status(mutation.mutation_id())
                .ok_or_else(|| corrupt("managed mutation status is missing from replay"))?;
            if status != codepursuit_core::ManagedMutationStatus::Finalized {
                for (_, reference) in mutation_references(mutation) {
                    store.verify_reference(reference).map_err(|error| {
                        SqliteJournalError::MutationStateCorrupt {
                            detail: format!(
                                "pending CAS reference {} is unavailable or corrupt: {error}",
                                reference.digest().to_lower_hex()
                            ),
                        }
                    })?;
                }
                let root_binding = if database_schema_version(&snapshot)? == DATABASE_SCHEMA_VERSION
                {
                    snapshot
                        .query_row(
                            "SELECT identity_schema_version, root_identity
                             FROM workspace_root_bindings
                             WHERE session_id = ?1 AND workspace_id = ?2",
                            params![self.session_id.as_str(), mutation.workspace_id().as_str()],
                            |row| Ok((row.get::<_, u16>(0)?, row.get::<_, Vec<u8>>(1)?)),
                        )
                        .optional()
                        .map_err(map_sqlite)?
                        .map(|(version, identity)| {
                            if version != codepursuit_core::PLATFORM_IDENTITY_VERSION_V1 {
                                return Err(corrupt(format!(
                                    "unsupported Workspace root identity schema {version}"
                                )));
                            }
                            let identity = codepursuit_core::PlatformFileIdentityV1::new(identity)
                                .map_err(|error| {
                                    corrupt(format!(
                                        "invalid Workspace root binding payload: {error}"
                                    ))
                                })?;
                            Ok(WorkspaceRootBindingV1::new(
                                mutation.workspace_id().clone(),
                                identity,
                            ))
                        })
                        .transpose()?
                } else {
                    None
                };
                report.pending_mutations.push(PendingMutation {
                    mutation_id: mutation.mutation_id().clone(),
                    workspace_id: mutation.workspace_id().clone(),
                    relative_target: mutation.relative_target().clone(),
                    move_destination: mutation.move_destination().cloned(),
                    operation: mutation.operation(),
                    status,
                    settlement: authoritative
                        .projection
                        .managed_mutation_settlement(mutation.mutation_id()),
                    root_binding,
                });
            }
        }
        let digests = snapshot
            .prepare("SELECT DISTINCT digest FROM mutation_blob_refs ORDER BY digest")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(map_sqlite)?;
        for digest in digests {
            referenced.insert(
                codepursuit_core::Sha256Digest::from_lower_hex(&digest)
                    .map_err(|_| corrupt("invalid committed CAS digest"))?,
            );
        }
        referenced.extend(cas_attachment_references(&snapshot)?);
        let output_digests = snapshot
            .prepare("SELECT DISTINCT digest FROM tool_output_artifacts ORDER BY digest")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(map_sqlite)?;
        for digest in output_digests {
            referenced.insert(
                codepursuit_core::Sha256Digest::from_lower_hex(&digest)
                    .map_err(|_| corrupt("invalid committed tool output digest"))?,
            );
        }
        let web_source_digests = snapshot
            .prepare("SELECT DISTINCT digest FROM web_source_artifacts ORDER BY digest")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(map_sqlite)?;
        for digest in web_source_digests {
            referenced.insert(
                Sha256Digest::from_lower_hex(&digest)
                    .map_err(|_| corrupt("invalid committed web source digest"))?,
            );
        }
        let mcp_result_digests = snapshot
            .prepare("SELECT DISTINCT digest FROM mcp_result_artifacts ORDER BY digest")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(map_sqlite)?;
        for digest in mcp_result_digests {
            referenced.insert(
                Sha256Digest::from_lower_hex(&digest)
                    .map_err(|_| corrupt("invalid committed MCP result digest"))?,
            );
        }
        for entry in store.entries()? {
            match entry {
                CasEntry::Final(digest) if !referenced.contains(&digest) => {
                    report.orphan_blobs.push(OrphanBlob {
                        digest_sha256: digest.to_lower_hex(),
                    });
                }
                CasEntry::Final(_) => {}
                CasEntry::Temporary(entry_name) => {
                    report.pending_blobs.push(PendingBlob { entry_name });
                }
                CasEntry::Unknown(entry_name) => {
                    report.unknown_entries.push(UnknownCasEntry { entry_name });
                }
            }
        }
        report
            .pending_mutations
            .sort_by(|left, right| left.mutation_id.as_str().cmp(right.mutation_id.as_str()));
        report.orphan_blobs.sort();
        report.pending_blobs.sort();
        report.unknown_entries.sort();
        store.revalidate_namespace()?;
        snapshot.commit().map_err(map_sqlite)?;
        Ok(report)
    }

    fn install_loaded(&mut self, loaded: LoadedDatabaseState) {
        self.records = loaded.records;
        self.projection = loaded.projection;
        self.ledger = loaded.effective_ledger;
        self.last_event_sequence = loaded.last_sequence;
    }

    /// Commit the durable parent barrier for a direct local review Turn. It
    /// uses the same command/revision/event transaction as every other local
    /// journal fact, while the reducer keeps it free of model attempts.
    pub fn commit_review_started(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        review: ReviewStartedPayload,
    ) -> Result<JournalCommit, SqliteJournalError> {
        let reduction = reduce(
            &self.projection,
            ReducerCommand {
                expected_revision,
                action: ReducerAction::StartReview {
                    review: review.clone(),
                },
            },
        )
        .map_err(|error| SqliteJournalError::Sqlite {
            detail: format!("review start reduction failed: {error}"),
        })?;
        self.commit(
            command_id,
            expected_revision,
            reduction,
            vec![SemanticLedgerEntry::ReviewStarted { review }],
        )
    }

    /// Commit the bounded child result for a direct local review. A missing
    /// result remains representable as `None` for a commit failure; callers
    /// reopen and settle started-only records explicitly as OutcomeUnknown.
    pub fn commit_review_outcome(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        review: ReviewOutcomeCommittedPayload,
    ) -> Result<JournalCommit, SqliteJournalError> {
        let reduction = reduce(
            &self.projection,
            ReducerCommand {
                expected_revision,
                action: ReducerAction::CompleteReview {
                    review: review.clone(),
                },
            },
        )
        .map_err(|error| SqliteJournalError::Sqlite {
            detail: format!("review outcome reduction failed: {error}"),
        })?;
        self.commit(
            command_id,
            expected_revision,
            reduction,
            vec![SemanticLedgerEntry::ReviewOutcomeCommitted { review }],
        )
    }

    /// Persist the command and scope before the caller is allowed to spawn it.
    pub fn commit_local_shell_started(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        shell: LocalShellStartedPayload,
    ) -> Result<JournalCommit, SqliteJournalError> {
        self.commit_local_shell_started_with_consumption(command_id, expected_revision, shell, None)
    }

    pub fn commit_local_shell_started_with_consumption(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        shell: LocalShellStartedPayload,
        consumption: Option<&InputConsumption>,
    ) -> Result<JournalCommit, SqliteJournalError> {
        let reduction = reduce(
            &self.projection,
            ReducerCommand {
                expected_revision,
                action: ReducerAction::StartLocalShell {
                    shell: shell.clone(),
                },
            },
        )
        .map_err(|error| SqliteJournalError::Sqlite {
            detail: format!("local shell start reduction failed: {error}"),
        })?;
        self.commit_with_consumption(
            command_id,
            expected_revision,
            reduction,
            vec![SemanticLedgerEntry::LocalShellStarted { shell }],
            consumption,
        )
    }

    /// Persist a bounded inline result. OutcomeUnknown also records the generic
    /// recovery gate in this same journal transaction through the reducer.
    pub fn commit_local_shell_outcome(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        shell: LocalShellOutcomeCommittedPayload,
    ) -> Result<JournalCommit, SqliteJournalError> {
        let reduction = reduce(
            &self.projection,
            ReducerCommand {
                expected_revision,
                action: ReducerAction::CompleteLocalShell {
                    shell: shell.clone(),
                },
            },
        )
        .map_err(|error| SqliteJournalError::Sqlite {
            detail: format!("local shell outcome reduction failed: {error}"),
        })?;
        self.commit(
            command_id,
            expected_revision,
            reduction,
            vec![SemanticLedgerEntry::LocalShellOutcomeCommitted { shell }],
        )
    }

    pub fn commit(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
    ) -> Result<JournalCommit, SqliteJournalError> {
        self.commit_with_consumption(command_id, expected_revision, reduction, ledger_delta, None)
    }

    pub fn commit_start_turn(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
        consumption: Option<&InputConsumption>,
    ) -> Result<JournalCommit, SqliteJournalError> {
        self.commit_with_consumption(
            command_id,
            expected_revision,
            reduction,
            ledger_delta,
            consumption,
        )
    }

    fn commit_with_consumption(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
        consumption: Option<&InputConsumption>,
    ) -> Result<JournalCommit, SqliteJournalError> {
        let queue_id = match consumption {
            Some(InputConsumption::Queue { queue_id }) => Some(queue_id.as_str()),
            _ => None,
        };
        let consumption_json = encode_input_consumption(consumption)?;
        if reduction.events().iter().any(|event| {
            matches!(
                event,
                codepursuit_core::ReducerEvent::LocalShellOutcomeCommitted { shell }
                    if shell.result.as_ref().is_some_and(|result| {
                        !result.output_references().is_empty()
                            || !result.image_references().is_empty()
                            || result.web_source().is_some()
                            || result.mcp_result().is_some()
                    })
            )
        }) {
            return Err(SqliteJournalError::LocalShellResultHasReferences);
        }
        if reduction.events().iter().any(|event| {
            matches!(
                event,
                codepursuit_core::ReducerEvent::WorkspaceMutationPrepared { .. }
                    | codepursuit_core::ReducerEvent::WorkspaceMutationApplied { .. }
                    | codepursuit_core::ReducerEvent::WorkspaceMutationFinalized { .. }
                    | codepursuit_core::ReducerEvent::WorkspaceMutationConflictRecorded { .. }
                    | codepursuit_core::ReducerEvent::WorkspaceMutationRecoveryRequired { .. }
            )
        }) {
            return Err(
                if reduction.events().iter().any(|event| {
                    matches!(
                        event,
                        codepursuit_core::ReducerEvent::WorkspaceMutationPrepared { .. }
                    )
                }) {
                    SqliteJournalError::ManagedMutationRequiresPrepareApi
                } else {
                    SqliteJournalError::ManagedMutationRequiresPhaseApi
                },
            );
        }
        let observer = &mut self.commit_observer;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;

        let existing_command = transaction
            .query_row(
                "SELECT input_consumption_json FROM runtime_commands
                 WHERE session_id = ?1 AND command_id = ?2",
                params![self.session_id.as_str(), command_id.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        if let Some(existing_consumption) = existing_command {
            if existing_consumption != consumption_json {
                return Err(SqliteJournalError::CommandIdConflict { command_id });
            }
            let authoritative = load_database_state(&transaction, &self.initial)?;
            let (index, existing) = authoritative
                .records
                .iter()
                .enumerate()
                .find(|(_, record)| record.command_id() == &command_id)
                .ok_or_else(|| SqliteJournalError::CorruptDatabase {
                    detail: "command identity exists without a recoverable transaction".to_owned(),
                })?;
            if matches_existing(existing, expected_revision, &reduction, &ledger_delta) {
                let replayed = replay_records(&self.initial, &authoritative.records[..=index])?;
                if replayed.projection == *reduction.state() {
                    if let Some(queue_id) = queue_id {
                        let still_present = transaction
                            .query_row(
                                "SELECT 1 FROM follow_up_queue
                                 WHERE session_id = ?1 AND queue_id = ?2",
                                params![self.session_id.as_str(), queue_id],
                                |_| Ok(()),
                            )
                            .optional()
                            .map_err(map_sqlite)?
                            .is_some();
                        if still_present {
                            return Err(SqliteJournalError::CorruptDatabase {
                                detail: format!(
                                    "queue item {queue_id} remains after its StartTurn command"
                                ),
                            });
                        }
                    }
                    drop(transaction);
                    self.records = authoritative.records;
                    self.projection = authoritative.projection;
                    self.ledger = authoritative.effective_ledger;
                    self.last_event_sequence = authoritative.last_sequence;
                    return Ok(JournalCommit::AlreadyCommitted);
                }
            }
            return Err(SqliteJournalError::CommandIdConflict { command_id });
        }

        let (current_revision, last_sequence) = projection_cursor(&transaction, &self.session_id)?;
        if expected_revision != current_revision {
            return Err(SqliteJournalError::RevisionConflict {
                expected: expected_revision,
                current: current_revision,
            });
        }
        if let Some(queue_id) = queue_id {
            let head = transaction
                .query_row(
                    "SELECT queue_id FROM follow_up_queue
                     WHERE session_id = ?1 ORDER BY ordinal LIMIT 1",
                    [self.session_id.as_str()],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(map_sqlite)?
                .ok_or_else(|| SqliteJournalError::FollowUpQueueNotFound {
                    queue_id: queue_id.to_owned(),
                })?;
            if head != queue_id {
                return Err(SqliteJournalError::FollowUpQueueStale {
                    queue_id: queue_id.to_owned(),
                });
            }
        }
        let staged_transaction = build_transaction_from_projection(
            &self.projection,
            last_sequence,
            &command_id,
            expected_revision,
            &reduction,
            ledger_delta,
        )?;
        let is_user_acceptance = staged_transaction.events().iter().any(|record| {
            matches!(
                record.event(),
                codepursuit_core::ReducerEvent::TurnStarted { .. }
                    | codepursuit_core::ReducerEvent::TurnInputAccepted { .. }
            )
        }) && staged_transaction.ledger().iter().any(|entry| {
            matches!(
                entry,
                SemanticLedgerEntry::UserInputAccepted {
                    source: TurnInputSource::User,
                    ..
                }
            )
        });

        let is_shell_start = staged_transaction.events().iter().any(|record| {
            matches!(
                record.event(),
                codepursuit_core::ReducerEvent::LocalShellStarted { .. }
            )
        }) && staged_transaction
            .ledger()
            .iter()
            .any(|entry| matches!(entry, SemanticLedgerEntry::LocalShellStarted { .. }));
        if consumption.is_some() && !is_user_acceptance && !is_shell_start {
            return Err(SqliteJournalError::InputVersionConflict {
                detail: "input consumption requires user-input acceptance".to_owned(),
            });
        }

        let consumer = staged_transaction.events().iter().find_map(|record| {
            let (turn_id, guidance) = match record.event() {
                codepursuit_core::ReducerEvent::TurnStarted { turn_id } => (turn_id, false),
                codepursuit_core::ReducerEvent::TurnInputAccepted { turn_id } => (turn_id, true),
                _ => return None,
            };
            if !staged_transaction.ledger().iter().any(|entry| matches!(entry,
                SemanticLedgerEntry::UserInputAccepted { turn_id: accepted, source: TurnInputSource::User, .. } if accepted == turn_id)) {
                return None;
            }
            Some(if guidance {
                InputAttempt::Guidance { command_id: command_id.clone(), turn_id: turn_id.clone() }
            } else {
                InputAttempt::StartTurn { command_id: command_id.clone(), turn_id: turn_id.clone() }
            })
        });

        insert_command(
            &transaction,
            &self.session_id,
            &staged_transaction,
            consumption,
        )?;
        insert_events(&transaction, &staged_transaction)?;
        insert_tool_output_artifacts(&transaction, &self.session_id, &staged_transaction)?;
        insert_tool_image_references(&transaction, &staged_transaction)?;
        web_source::insert_web_source_artifacts(
            &transaction,
            &self.session_id,
            &staged_transaction,
        )?;
        mcp_result::insert_mcp_result_artifacts(
            &transaction,
            &self.session_id,
            &staged_transaction,
        )?;
        insert_ledger(&transaction, &self.session_id, &staged_transaction)?;
        let next_projection = reduction.into_state();
        update_projection_cursor(
            &transaction,
            &self.session_id,
            expected_revision,
            staged_transaction.next_revision(),
            staged_transaction
                .events()
                .last()
                .expect("a validated transaction is non-empty")
                .sequence(),
        )?;
        consume_input(
            &transaction,
            &self.session_id,
            consumption,
            consumer.as_ref(),
        )?;
        notify(observer, SqliteCommitStage::BeforeCommit);
        transaction
            .commit()
            .map_err(|error| SqliteJournalError::CommitOutcomeUnknown {
                command_id: command_id.clone(),
                detail: error.to_string(),
            })?;
        notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);

        self.records.push(staged_transaction.clone());
        self.projection = next_projection;
        self.ledger
            .entries
            .extend(staged_transaction.ledger().iter().cloned());
        self.last_event_sequence = staged_transaction
            .events()
            .last()
            .expect("a validated transaction is non-empty")
            .sequence();
        Ok(JournalCommit::Committed)
    }
}

impl RuntimeJournal for SqliteRuntimeJournal {
    fn projection(&self) -> &SessionState {
        self.projection()
    }

    fn ledger(&self) -> &[SemanticLedgerEntry] {
        self.ledger()
    }

    fn inherited_session_ends(&self) -> &[usize] {
        &self.ledger.inherited_session_ends
    }

    fn commit(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
    ) -> Result<JournalCommit, RuntimePortError> {
        SqliteRuntimeJournal::commit(self, command_id, expected_revision, reduction, ledger_delta)
            .map_err(SqliteJournalError::into_runtime_port_error)
    }

    fn commit_start_turn(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
        consumption: Option<&InputConsumption>,
    ) -> Result<JournalCommit, RuntimePortError> {
        SqliteRuntimeJournal::commit_start_turn(
            self,
            command_id,
            expected_revision,
            reduction,
            ledger_delta,
            consumption,
        )
        .map_err(SqliteJournalError::into_runtime_port_error)
    }
}

impl SqliteJournalError {
    fn into_runtime_port_error(self) -> RuntimePortError {
        let kind = match &self {
            Self::Busy { .. } => RuntimePortErrorKind::Busy,
            Self::RevisionConflict { expected, current } => {
                RuntimePortErrorKind::RevisionConflict {
                    expected: *expected,
                    current: *current,
                }
            }
            Self::CommandIdConflict { command_id } => RuntimePortErrorKind::CommandIdConflict {
                command_id: command_id.clone(),
            },
            Self::CommitOutcomeUnknown { command_id, .. } => {
                RuntimePortErrorKind::CommitOutcomeUnknown {
                    command_id: command_id.clone(),
                }
            }
            _ => RuntimePortErrorKind::Other,
        };
        let detail = self.to_string();
        RuntimePortError::with_kind(kind, detail)
    }
}

struct LoadedDatabaseState {
    records: Vec<ExecutionTransaction>,
    projection: SessionState,
    effective_ledger: EffectiveLedger,
    last_sequence: EventSequence,
}

struct SessionHeader {
    initial_context_epoch: ContextEpoch,
    initial_compacted_ledger_entries: u64,
    descriptor: Option<SessionDescriptor>,
    lineage: Option<SessionLineage>,
}

fn load_session_header(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<SessionHeader, SqliteJournalError> {
    let row = connection
        .query_row(
            "SELECT initial_context_epoch, initial_compacted_ledger_entries, descriptor_json,
                    parent_session_id, parent_checkpoint_id
             FROM runtime_sessions WHERE session_id = ?1",
            [session_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(map_sqlite)?
        .ok_or_else(|| SqliteJournalError::SessionNotFound {
            session_id: session_id.clone(),
        })?;
    let descriptor = row
        .2
        .as_deref()
        .map(decode_descriptor)
        .transpose()
        .map_err(|detail| SqliteJournalError::Codec { detail })?;
    let lineage = decode_session_lineage(row.3, row.4)?;
    Ok(SessionHeader {
        initial_context_epoch: ContextEpoch(from_sqlite_u64(row.0, "initial context epoch")?),
        initial_compacted_ledger_entries: from_sqlite_u64(
            row.1,
            "initial compacted ledger entries",
        )?,
        descriptor,
        lineage,
    })
}

fn decode_session_lineage(
    parent_session: Option<String>,
    parent_checkpoint: Option<String>,
) -> Result<Option<SessionLineage>, SqliteJournalError> {
    match (parent_session, parent_checkpoint) {
        (Some(parent_session), Some(parent_checkpoint)) => Ok(Some(SessionLineage::new(
            SessionId::new(parent_session).map_err(|error| corrupt(error.to_string()))?,
            CheckpointId::new(parent_checkpoint).map_err(|error| corrupt(error.to_string()))?,
        ))),
        (None, None) => Ok(None),
        _ => Err(corrupt("incomplete Session lineage")),
    }
}

fn load_session_lineage(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Option<SessionLineage>, SqliteJournalError> {
    let row = connection
        .query_row(
            "SELECT parent_session_id, parent_checkpoint_id
             FROM runtime_sessions WHERE session_id = ?1",
            [session_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .map_err(map_sqlite)?;
    decode_session_lineage(row.0, row.1)
}

fn lineage_history_frontiers(
    connection: &Connection,
    lineage: &SessionLineage,
) -> Result<(u64, EventSequence), SqliteJournalError> {
    let (ledger_count, event_sequence) = connection
        .query_row(
            "SELECT ledger_entry_count, last_event_sequence FROM checkpoints
             WHERE checkpoint_id = ?1 AND session_id = ?2",
            params![
                lineage.parent_checkpoint_id().as_str(),
                lineage.parent_session_id().as_str(),
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .map_err(map_sqlite)?;
    Ok((
        from_sqlite_u64(ledger_count, "tool output checkpoint ledger frontier")?,
        EventSequence(from_sqlite_u64(
            event_sequence,
            "tool output checkpoint event sequence",
        )?),
    ))
}

/// Resolve immutable ancestor bounds once when entering the Session. A newer
/// fork can shorten an inherited prefix, so each older anchor also receives
/// that ledger bound rather than restoring its original longer event cutoff.
fn ancestor_tool_output_event_sequences(
    connection: &Connection,
    mut lineage: Option<SessionLineage>,
) -> Result<Vec<(SessionId, EventSequence)>, SqliteJournalError> {
    let mut ancestors = Vec::new();
    let mut ledger_bound = u64::MAX;
    while let Some(current) = lineage {
        let (anchor_ledger_count, anchor_event_sequence) =
            lineage_history_frontiers(connection, &current)?;
        ledger_bound = ledger_bound.min(anchor_ledger_count);
        let parent_session_id = current.parent_session_id();
        let parent_lineage = load_session_lineage(connection, parent_session_id)?;
        let event_sequence = if ledger_bound < anchor_ledger_count {
            let inherited_ledger_count = parent_lineage
                .as_ref()
                .map(|lineage| lineage_history_frontiers(connection, lineage))
                .transpose()?
                .map_or(0, |(ledger_count, _)| ledger_count);
            if ledger_bound <= inherited_ledger_count {
                EventSequence(0)
            } else {
                let local_ledger_index = usize::try_from(ledger_bound - inherited_ledger_count)
                    .map_err(|_| SqliteJournalError::NumericOutOfRange {
                        field: "tool output local ledger frontier",
                    })?;
                let shorter = event_sequence_before_local_ledger_entry(
                    connection,
                    parent_session_id,
                    local_ledger_index,
                )?;
                EventSequence(shorter.0.min(anchor_event_sequence.0))
            }
        } else {
            anchor_event_sequence
        };
        ancestors.push((parent_session_id.clone(), event_sequence));
        lineage = parent_lineage;
    }
    Ok(ancestors)
}

fn load_workspace_bindings(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Vec<WorkspaceRootBindingV1>, SqliteJournalError> {
    let mut statement = connection
        .prepare(
            "SELECT workspace_id, identity_schema_version, root_identity
             FROM workspace_root_bindings WHERE session_id = ?1 ORDER BY workspace_id",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map([session_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u16>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })
        .map_err(map_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sqlite)?;
    rows.into_iter()
        .map(|(workspace_id, version, identity)| {
            if version != codepursuit_core::PLATFORM_IDENTITY_VERSION_V1 {
                return Err(corrupt("unsupported Workspace identity schema"));
            }
            workspace_binding(workspace_id, identity)
                .map_err(|detail| SqliteJournalError::Codec { detail })
        })
        .collect()
}

fn write_input_draft(
    connection: &Connection,
    session_id: &SessionId,
    input: &str,
    attachments: &[InputAttachmentSelection],
) -> Result<(), SqliteJournalError> {
    let current = connection
        .query_row(
            "SELECT version FROM session_input_drafts WHERE session_id = ?1",
            [session_id.as_str()],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    let version = match current {
        Some(value) => from_sqlite_u64(value, "input draft version")?
            .checked_add(1)
            .ok_or_else(|| SqliteJournalError::InputVersionConflict {
                detail: "composer version exhausted".to_owned(),
            })?,
        None => 1,
    };
    write_versioned_input_draft(
        connection,
        session_id,
        &SessionInputDraft {
            version,
            input: input.to_owned(),
            attachments: attachments.to_vec(),
        },
    )
}

fn write_versioned_input_draft(
    connection: &Connection,
    session_id: &SessionId,
    draft: &SessionInputDraft,
) -> Result<(), SqliteJournalError> {
    let input = &draft.input;
    let attachments_json = encode_input_draft_attachments(input, &draft.attachments)?;
    let version = to_sqlite_u64(draft.version, "input draft version")?;
    let changed = connection.execute(
        "INSERT INTO session_input_drafts(session_id, version, input, attachments_json)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(session_id) DO UPDATE SET version = excluded.version,
             input = excluded.input, attachments_json = excluded.attachments_json
         WHERE excluded.version > session_input_drafts.version OR
             (excluded.version = session_input_drafts.version AND excluded.input = session_input_drafts.input AND excluded.attachments_json = session_input_drafts.attachments_json)",
        params![session_id.as_str(), version, input, attachments_json],
    ).map_err(map_sqlite)?;
    if changed == 0 {
        return Err(SqliteJournalError::InputVersionConflict {
            detail: "composer snapshot is older than, or differs from, the saved version"
                .to_owned(),
        });
    }
    Ok(())
}

fn encode_input_draft_attachments(
    input: &str,
    attachments: &[InputAttachmentSelection],
) -> Result<String, SqliteJournalError> {
    validate_input_selections(attachments)?;
    let stored_attachments = attachments
        .iter()
        .map(StoredFollowUpAttachmentV1::from)
        .collect::<Vec<_>>();
    let attachments_json =
        serde_json::to_string(&stored_attachments).map_err(|error| SqliteJournalError::Codec {
            detail: format!("Session input draft attachment encoding failed: {error}"),
        })?;
    if input.len() > MAX_SESSION_INPUT_DRAFT_BYTES {
        return Err(SqliteJournalError::SessionInputDraftContentTooLarge {
            maximum: MAX_SESSION_INPUT_DRAFT_BYTES,
        });
    }
    if input.len().saturating_add(attachments_json.len()) > MAX_FOLLOW_UP_QUEUE_CONTENT_BYTES {
        return Err(SqliteJournalError::SessionInputDraftContentTooLarge {
            maximum: MAX_FOLLOW_UP_QUEUE_CONTENT_BYTES,
        });
    }
    Ok(attachments_json)
}

/// Find the beginning of the command owning a local ledger entry. Turn start
/// and accepted request are committed together, so this excludes every event
/// in the selected request's startup transaction.
fn event_sequence_before_local_ledger_entry(
    connection: &Connection,
    session_id: &SessionId,
    local_ledger_index: usize,
) -> Result<EventSequence, SqliteJournalError> {
    let first_sequence = connection
        .query_row(
            "SELECT MIN(sequence) FROM execution_events
             WHERE session_id = ?1 AND command_id = (
                 SELECT ledger.command_id FROM semantic_ledger AS ledger
                 JOIN runtime_commands AS command
                   ON command.session_id = ledger.session_id
                  AND command.command_id = ledger.command_id
                 WHERE ledger.session_id = ?1
                 ORDER BY command.next_revision, ledger.ordinal
                 LIMIT 1 OFFSET ?2
             )",
            params![
                session_id.as_str(),
                to_sqlite_usize(local_ledger_index, "local fork ledger index")?,
            ],
            |row| row.get::<_, i64>(0),
        )
        .map_err(map_sqlite)?;
    Ok(EventSequence(
        from_sqlite_u64(first_sequence, "fork request first event sequence")? - 1,
    ))
}

fn capture_checkpoint(
    connection: &Connection,
    session_id: &SessionId,
    projection: &SessionState,
    ledger_entry_count: u64,
    checkpoint_id: CheckpointId,
    purpose: CheckpointPurpose,
    expected_revision: Revision,
) -> Result<Checkpoint, SqliteJournalError> {
    let (current_revision, last_event_sequence) = projection_cursor(connection, session_id)?;
    if current_revision != expected_revision {
        return Err(SqliteJournalError::RevisionConflict {
            expected: expected_revision,
            current: current_revision,
        });
    }
    if projection.revision() != expected_revision {
        return Err(SqliteJournalError::RevisionConflict {
            expected: expected_revision,
            current: projection.revision(),
        });
    }
    if purpose == CheckpointPurpose::Fork
        && projection.current_turn().is_some_and(|turn| {
            turn.terminal() == Some(codepursuit_core::TurnTerminalState::RecoveryRequired)
        })
    {
        return Err(SqliteJournalError::ForkRequiresRecovery);
    }
    if projection
        .current_turn()
        .is_some_and(|turn| turn.terminal().is_none())
    {
        return Err(SqliteJournalError::CheckpointNotStable);
    }
    if projection.managed_mutations().iter().any(|record| {
        projection.managed_mutation_status(record.mutation_id())
            != Some(codepursuit_core::ManagedMutationStatus::Finalized)
    }) {
        return Err(SqliteJournalError::CheckpointHasUnsettledMutation);
    }
    let descriptor = load_session_header(connection, session_id)?
        .descriptor
        .ok_or(SqliteJournalError::SessionDescriptorMissing)?;
    let workspaces = load_workspace_bindings(connection, session_id)?;
    if workspaces.is_empty() {
        return Err(SqliteJournalError::CheckpointRequiresWorkspace);
    }
    Ok(Checkpoint::new(
        checkpoint_id,
        purpose,
        session_id.clone(),
        projection.revision(),
        last_event_sequence,
        ledger_entry_count,
        projection.managed_mutations().len() as u64,
        projection.context_epoch(),
        projection.compacted_ledger_entries(),
        descriptor,
        workspaces,
    ))
}

fn insert_checkpoint(
    connection: &Connection,
    checkpoint: &Checkpoint,
) -> Result<(), SqliteJournalError> {
    if let Some(existing) = load_checkpoint_optional(connection, checkpoint.checkpoint_id(), None)?
    {
        if existing == *checkpoint {
            return Ok(());
        }
        return Err(SqliteJournalError::CheckpointConflict {
            checkpoint_id: checkpoint.checkpoint_id().clone(),
        });
    }
    connection
        .execute(
            "INSERT INTO checkpoints(
                checkpoint_id, purpose, session_id, revision, last_event_sequence,
                ledger_entry_count, managed_mutation_count, context_epoch,
                compacted_ledger_entries
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                checkpoint.checkpoint_id().as_str(),
                checkpoint.purpose().as_str(),
                checkpoint.session_id().as_str(),
                to_sqlite_u64(checkpoint.revision().0, "checkpoint revision")?,
                to_sqlite_u64(
                    checkpoint.last_event_sequence().0,
                    "checkpoint event sequence"
                )?,
                to_sqlite_u64(
                    checkpoint.ledger_entry_count(),
                    "checkpoint ledger frontier"
                )?,
                to_sqlite_u64(
                    checkpoint.managed_mutation_count(),
                    "checkpoint mutation frontier"
                )?,
                to_sqlite_u64(checkpoint.context_epoch().0, "checkpoint context epoch")?,
                to_sqlite_u64(
                    checkpoint.compacted_ledger_entries(),
                    "checkpoint compacted frontier"
                )?,
            ],
        )
        .map_err(map_sqlite)?;
    for workspace in checkpoint.workspaces() {
        connection
            .execute(
                "INSERT INTO checkpoint_workspace_bindings(
                    checkpoint_id, session_id, workspace_id
                 ) VALUES (?1, ?2, ?3)",
                params![
                    checkpoint.checkpoint_id().as_str(),
                    checkpoint.session_id().as_str(),
                    workspace.workspace_id().as_str(),
                ],
            )
            .map_err(map_sqlite)?;
    }
    Ok(())
}

fn insert_checkpoint_child(
    connection: &Connection,
    checkpoint: &Checkpoint,
    child_session_id: &SessionId,
    collaboration_mode: Option<SessionCollaborationMode>,
) -> Result<bool, SqliteJournalError> {
    let descriptor = collaboration_mode.map_or_else(
        || checkpoint.descriptor().clone(),
        |mode| {
            checkpoint
                .descriptor()
                .clone()
                .with_collaboration_mode(mode)
        },
    );
    insert_bound_child(
        connection,
        checkpoint,
        child_session_id,
        &descriptor,
        checkpoint.workspaces(),
    )
}

fn insert_bound_child(
    connection: &Connection,
    checkpoint: &Checkpoint,
    child_session_id: &SessionId,
    descriptor: &SessionDescriptor,
    workspaces: &[WorkspaceRootBindingV1],
) -> Result<bool, SqliteJournalError> {
    let existing = connection
        .query_row(
            "SELECT parent_session_id, parent_checkpoint_id FROM runtime_sessions
             WHERE session_id = ?1",
            [child_session_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()
        .map_err(map_sqlite)?;
    if let Some((parent_session, parent_checkpoint)) = existing {
        if parent_session.as_deref() == Some(checkpoint.session_id().as_str())
            && parent_checkpoint.as_deref() == Some(checkpoint.checkpoint_id().as_str())
        {
            return Ok(false);
        }
        return Err(SqliteJournalError::SessionAlreadyExists {
            session_id: child_session_id.clone(),
        });
    }
    let initial_epoch = checkpoint.context_epoch().0.checked_add(1).ok_or(
        SqliteJournalError::NumericOutOfRange {
            field: "child context epoch",
        },
    )?;
    let descriptor_json =
        encode_descriptor(descriptor).map_err(|detail| SqliteJournalError::Codec { detail })?;
    connection
        .execute(
            "INSERT INTO runtime_sessions(
                session_id, initial_context_epoch, initial_compacted_ledger_entries,
                descriptor_json, parent_session_id, parent_checkpoint_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                child_session_id.as_str(),
                to_sqlite_u64(initial_epoch, "child context epoch")?,
                to_sqlite_u64(
                    checkpoint.compacted_ledger_entries(),
                    "child compacted frontier"
                )?,
                descriptor_json,
                checkpoint.session_id().as_str(),
                checkpoint.checkpoint_id().as_str(),
            ],
        )
        .map_err(map_sqlite)?;
    connection
        .execute(
            "INSERT INTO runtime_projection(session_id, revision, last_event_sequence)
             VALUES (?1, 0, 0)",
            [child_session_id.as_str()],
        )
        .map_err(map_sqlite)?;
    for workspace in workspaces {
        connection
            .execute(
                "INSERT INTO workspace_root_bindings(
                    session_id, workspace_id, identity_schema_version, root_identity
                 ) VALUES (?1, ?2, ?3, ?4)",
                params![
                    child_session_id.as_str(),
                    workspace.workspace_id().as_str(),
                    codepursuit_core::PLATFORM_IDENTITY_VERSION_V1,
                    workspace.root_identity().as_bytes(),
                ],
            )
            .map_err(map_sqlite)?;
    }
    Ok(true)
}

fn load_checkpoint_optional(
    connection: &Connection,
    checkpoint_id: &CheckpointId,
    purpose: Option<CheckpointPurpose>,
) -> Result<Option<Checkpoint>, SqliteJournalError> {
    let row = connection
        .query_row(
            "SELECT c.session_id, c.revision, c.last_event_sequence, c.ledger_entry_count,
                    c.managed_mutation_count, c.context_epoch, c.compacted_ledger_entries,
                    s.descriptor_json, c.purpose
             FROM checkpoints c
             JOIN runtime_sessions s ON s.session_id = c.session_id
             WHERE c.checkpoint_id = ?1 AND (?2 IS NULL OR c.purpose = ?2)",
            params![
                checkpoint_id.as_str(),
                purpose.map(CheckpointPurpose::as_str)
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                ))
            },
        )
        .optional()
        .map_err(map_sqlite)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let descriptor =
        decode_descriptor(&row.7).map_err(|detail| SqliteJournalError::Codec { detail })?;
    let session_id = SessionId::new(row.0).map_err(|error| corrupt(error.to_string()))?;
    let workspaces = load_checkpoint_workspace_bindings(connection, checkpoint_id, &session_id)?;
    if workspaces.is_empty() {
        return Err(corrupt("checkpoint has no Workspace bindings"));
    }
    Ok(Some(Checkpoint::new(
        checkpoint_id.clone(),
        CheckpointPurpose::from_str(&row.8).map_err(corrupt)?,
        session_id,
        Revision(from_sqlite_u64(row.1, "checkpoint revision")?),
        EventSequence(from_sqlite_u64(row.2, "checkpoint event sequence")?),
        from_sqlite_u64(row.3, "checkpoint ledger frontier")?,
        from_sqlite_u64(row.4, "checkpoint mutation frontier")?,
        ContextEpoch(from_sqlite_u64(row.5, "checkpoint context epoch")?),
        from_sqlite_u64(row.6, "checkpoint compacted frontier")?,
        descriptor,
        workspaces,
    )))
}

fn load_checkpoint_workspace_bindings(
    connection: &Connection,
    checkpoint_id: &CheckpointId,
    session_id: &SessionId,
) -> Result<Vec<WorkspaceRootBindingV1>, SqliteJournalError> {
    let mut statement = connection
        .prepare(
            "SELECT binding.workspace_id, binding.identity_schema_version, binding.root_identity
             FROM checkpoint_workspace_bindings AS checkpoint_binding
             JOIN workspace_root_bindings AS binding
               ON binding.session_id = checkpoint_binding.session_id
              AND binding.workspace_id = checkpoint_binding.workspace_id
             WHERE checkpoint_binding.checkpoint_id = ?1
               AND checkpoint_binding.session_id = ?2
             ORDER BY binding.workspace_id",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map(
            params![checkpoint_id.as_str(), session_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u16>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .map_err(map_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sqlite)?;
    rows.into_iter()
        .map(|(workspace_id, version, identity)| {
            if version != codepursuit_core::PLATFORM_IDENTITY_VERSION_V1 {
                return Err(corrupt("unsupported checkpoint Workspace identity schema"));
            }
            workspace_binding(workspace_id, identity)
                .map_err(|detail| SqliteJournalError::Codec { detail })
        })
        .collect()
}

fn configure_connection(connection: &Connection) -> Result<(), SqliteJournalError> {
    configure_busy_timeout(connection)?;
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .map_err(map_sqlite)?;
    connection
        .pragma_update(None, "synchronous", "FULL")
        .map_err(map_sqlite)?;
    let mode: String = connection
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(map_sqlite)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(SqliteJournalError::CorruptDatabase {
            detail: format!("requested WAL mode but SQLite reported {mode}"),
        });
    }
    Ok(())
}

fn configure_busy_timeout(connection: &Connection) -> Result<(), SqliteJournalError> {
    connection
        .busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))
        .map_err(map_sqlite)?;
    Ok(())
}

fn initialize_schema(
    connection: &mut Connection,
    session_id: &SessionId,
    database_path: &Path,
) -> Result<(), SqliteJournalError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite)?;
    let schema = format!(
        r#"
        PRAGMA application_id = {DATABASE_APPLICATION_ID};
        PRAGMA user_version = {DATABASE_SCHEMA_VERSION};
        CREATE TABLE runtime_sessions (
            session_id TEXT PRIMARY KEY,
            name TEXT,
            initial_context_epoch INTEGER NOT NULL DEFAULT 0 CHECK(initial_context_epoch >= 0),
            initial_compacted_ledger_entries INTEGER NOT NULL DEFAULT 0
                CHECK(initial_compacted_ledger_entries >= 0),
            descriptor_json TEXT,
            parent_session_id TEXT,
            parent_checkpoint_id TEXT,
            CHECK ((parent_session_id IS NULL) = (parent_checkpoint_id IS NULL)),
            FOREIGN KEY(parent_session_id) REFERENCES runtime_sessions(session_id),
            FOREIGN KEY(parent_checkpoint_id, parent_session_id)
                REFERENCES checkpoints(checkpoint_id, session_id)
        ) STRICT;
        CREATE TABLE session_goals (
            session_id TEXT PRIMARY KEY,
            generation INTEGER NOT NULL CHECK(generation > 0),
            created_after_revision INTEGER NOT NULL CHECK(created_after_revision >= 0),
            objective TEXT NOT NULL CHECK(length(objective) <= 8192),
            status TEXT NOT NULL CHECK(status IN (
                'active', 'paused', 'blocked', 'budget_limited', 'usage_limited',
                'complete', 'cleared'
            )),
            reason TEXT CHECK(reason IS NULL OR length(reason) <= 8192),
            token_budget INTEGER CHECK(token_budget IS NULL OR token_budget > 0),
            known_tokens INTEGER NOT NULL CHECK(known_tokens >= 0),
            unknown_requests INTEGER NOT NULL CHECK(unknown_requests >= 0),
            next_request_sequence INTEGER NOT NULL CHECK(next_request_sequence >= 0),
            accepted_turn_id TEXT,
            UNIQUE(session_id, generation),
            CHECK ((status = 'cleared' AND objective = '') OR
                   (status != 'cleared' AND length(objective) > 0)),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        CREATE TABLE goal_pending_requests (
            session_id TEXT NOT NULL,
            generation INTEGER NOT NULL CHECK(generation > 0),
            request_sequence INTEGER NOT NULL CHECK(request_sequence > 0),
            attempt_id TEXT NOT NULL CHECK(length(attempt_id) > 0),
            scope TEXT NOT NULL CHECK(scope IN (
                'parent_model', 'compaction', 'permission_review', 'research_child', 'coding_child'
            )),
            PRIMARY KEY(session_id, generation, request_sequence),
            FOREIGN KEY(session_id, generation)
                REFERENCES session_goals(session_id, generation)
        ) STRICT;
        CREATE TABLE checkpoints (
            checkpoint_id TEXT PRIMARY KEY,
            purpose TEXT NOT NULL CHECK(purpose IN ('rewind', 'fork')),
            session_id TEXT NOT NULL,
            revision INTEGER NOT NULL CHECK(revision >= 0),
            last_event_sequence INTEGER NOT NULL CHECK(last_event_sequence >= 0),
            ledger_entry_count INTEGER NOT NULL CHECK(ledger_entry_count >= 0),
            managed_mutation_count INTEGER NOT NULL CHECK(managed_mutation_count >= 0),
            context_epoch INTEGER NOT NULL CHECK(context_epoch >= 0),
            compacted_ledger_entries INTEGER NOT NULL CHECK(compacted_ledger_entries >= 0),
            UNIQUE(checkpoint_id, session_id),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        CREATE TABLE runtime_commands (
            session_id TEXT NOT NULL,
            command_id TEXT NOT NULL,
            base_revision INTEGER NOT NULL CHECK(base_revision >= 0),
            next_revision INTEGER NOT NULL CHECK(next_revision = base_revision + 1),
            event_count INTEGER NOT NULL CHECK(event_count > 0),
            ledger_count INTEGER NOT NULL CHECK(ledger_count >= 0),
            started_queue_id TEXT,
            input_consumption_json TEXT,
            PRIMARY KEY(session_id, command_id),
            UNIQUE(session_id, next_revision),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        {QUEUED_INPUT_ACCEPTANCE_INDEX_SQL}
        CREATE TABLE execution_events (
            session_id TEXT NOT NULL,
            sequence INTEGER NOT NULL CHECK(sequence > 0),
            event_id TEXT NOT NULL UNIQUE,
            command_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
            turn_id TEXT NOT NULL,
            timestamp_milliseconds INTEGER NOT NULL,
            timestamp_source TEXT NOT NULL,
            public_event_schema_major INTEGER,
            public_event_schema_minor INTEGER,
            public_digest_input_version INTEGER,
            public_event_json TEXT,
            payload_json TEXT NOT NULL,
            CHECK (
                (public_event_schema_major IS NULL AND public_event_schema_minor IS NULL
                    AND public_digest_input_version IS NULL AND public_event_json IS NULL)
                OR
                (public_event_schema_major IS NOT NULL
                    AND public_event_schema_major BETWEEN 0 AND 65535
                    AND public_event_schema_minor IS NOT NULL
                    AND public_event_schema_minor BETWEEN 0 AND 65535
                    AND public_digest_input_version IS NOT NULL
                    AND public_digest_input_version BETWEEN 1 AND 65535
                    AND public_event_json IS NOT NULL)
            ),
            PRIMARY KEY(session_id, sequence),
            UNIQUE(session_id, command_id, ordinal),
            FOREIGN KEY(session_id, command_id)
                REFERENCES runtime_commands(session_id, command_id)
        ) STRICT;
        {EXECUTION_EVENTS_BY_ATTEMPT_INDEX_SQL}
        CREATE TABLE semantic_ledger (
            session_id TEXT NOT NULL,
            command_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
            payload_json TEXT NOT NULL,
            PRIMARY KEY(session_id, command_id, ordinal),
            FOREIGN KEY(session_id, command_id)
                REFERENCES runtime_commands(session_id, command_id)
        ) STRICT;
        CREATE TABLE runtime_projection (
            session_id TEXT PRIMARY KEY,
            revision INTEGER NOT NULL CHECK(revision >= 0),
            last_event_sequence INTEGER NOT NULL CHECK(last_event_sequence >= 0),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        CREATE TABLE follow_up_queue (
            session_id TEXT NOT NULL,
            queue_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL CHECK(ordinal > 0),
            kind TEXT NOT NULL CHECK(kind IN ('follow_up', 'guidance')),
            input TEXT NOT NULL CHECK(length(CAST(input AS BLOB)) > 0 AND length(CAST(input AS BLOB)) <= {MAX_SESSION_INPUT_DRAFT_BYTES}),
            attachments_json TEXT NOT NULL,
            PRIMARY KEY(session_id, queue_id),
            UNIQUE(session_id, ordinal),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        CREATE TABLE session_input_drafts (
            session_id TEXT PRIMARY KEY,
            version INTEGER NOT NULL CHECK(version >= 0),
            input TEXT NOT NULL CHECK(length(CAST(input AS BLOB)) <= {MAX_SESSION_INPUT_DRAFT_BYTES}),
            attachments_json TEXT NOT NULL,
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        CREATE TABLE session_input_materials (
            session_id TEXT NOT NULL,
            material_id TEXT NOT NULL CHECK(length(material_id) > 0),
            source_blob_json TEXT NOT NULL,
            PRIMARY KEY(session_id, material_id),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        CREATE TABLE recovered_inputs (
            session_id TEXT NOT NULL,
            recovery_id TEXT NOT NULL CHECK(length(recovery_id) > 0),
            ordinal INTEGER NOT NULL CHECK(ordinal > 0),
            version INTEGER NOT NULL CHECK(version >= 0),
            input TEXT NOT NULL CHECK(length(CAST(input AS BLOB)) <= {MAX_SESSION_INPUT_DRAFT_BYTES}),
            payload_json TEXT NOT NULL,
            submission_json TEXT,
            PRIMARY KEY(session_id, recovery_id),
            UNIQUE(session_id, ordinal),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        CREATE TABLE session_recovery_edits (
            session_id TEXT PRIMARY KEY,
            recovery_id TEXT NOT NULL CHECK(length(recovery_id) > 0),
            base_version INTEGER NOT NULL CHECK(base_version >= 0),
            edit_version INTEGER NOT NULL CHECK(edit_version >= 0),
            input TEXT NOT NULL CHECK(length(CAST(input AS BLOB)) <= {MAX_SESSION_INPUT_DRAFT_BYTES}),
            attachments_json TEXT NOT NULL,
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        CREATE TABLE background_research_tasks (
            session_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            child_session_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            attempt_id TEXT NOT NULL,
            tool_call_id TEXT NOT NULL,
            effect_id TEXT NOT NULL,
            intent_digest TEXT NOT NULL,
            objective TEXT NOT NULL CHECK(length(objective) > 0 AND length(objective) <= 8192),
            model TEXT NOT NULL CHECK(length(model) > 0),
            effort TEXT,
            state TEXT NOT NULL CHECK(state IN (
                'running', 'stop_requested', 'completed', 'cancelled', 'timed_out',
                'failed', 'outcome_unknown'
            )),
            terminal_json TEXT CHECK(terminal_json IS NULL OR length(terminal_json) <= 65536),
            created_at_milliseconds INTEGER NOT NULL,
            updated_at_milliseconds INTEGER NOT NULL,
            PRIMARY KEY(session_id, task_id),
            UNIQUE(session_id, attempt_id, effect_id),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        CREATE UNIQUE INDEX background_research_tasks_unresolved_child
            ON background_research_tasks(session_id, child_session_id)
            WHERE state IN ('running', 'stop_requested', 'outcome_unknown');
        CREATE INDEX background_research_tasks_live
            ON background_research_tasks(session_id, state)
            WHERE state IN ('running', 'stop_requested');
        CREATE TABLE background_process_tasks (
            session_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            attempt_id TEXT NOT NULL,
            tool_call_id TEXT NOT NULL,
            effect_id TEXT NOT NULL,
            intent_digest TEXT NOT NULL,
            program TEXT NOT NULL CHECK(length(program) > 0),
            cwd TEXT,
            sandbox_level TEXT NOT NULL CHECK(sandbox_level IN ('strong', 'guarded')),
            filesystem_scope TEXT NOT NULL CHECK(filesystem_scope IN ('workspace', 'host', 'none')),
            network_scope TEXT NOT NULL CHECK(network_scope IN ('denied', 'host')),
            timeout_ms INTEGER NOT NULL CHECK(
                timeout_ms >= 0 AND timeout_ms <= {MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS}
            ),
            state TEXT NOT NULL CHECK(state IN (
                'starting', 'running', 'stop_requested', 'exited', 'cancelled',
                'timed_out', 'failed', 'outcome_unknown'
            )),
            ready INTEGER NOT NULL CHECK(ready IN (0, 1)),
            terminal_json TEXT,
            created_at_milliseconds INTEGER NOT NULL,
            updated_at_milliseconds INTEGER NOT NULL,
            PRIMARY KEY(session_id, task_id),
            UNIQUE(session_id, attempt_id, effect_id),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
        ) STRICT;
        {BACKGROUND_PROCESS_TASK_UNKNOWN_INDEX_SQL}
        CREATE TABLE background_process_task_output (
            session_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            stream TEXT NOT NULL CHECK(stream IN ('stdout', 'stderr')),
            digest_algorithm TEXT NOT NULL CHECK(digest_algorithm = 'sha256'),
            digest TEXT NOT NULL CHECK(length(digest) = 64 AND digest = lower(digest)),
            size_bytes INTEGER NOT NULL CHECK(size_bytes > 0 AND size_bytes <= 524288),
            head_bytes INTEGER NOT NULL CHECK(head_bytes >= 0 AND head_bytes <= size_bytes),
            unavailable_bytes INTEGER NOT NULL CHECK(unavailable_bytes >= 0),
            media_type TEXT NOT NULL CHECK(media_type = 'text/plain'),
            sensitivity TEXT NOT NULL CHECK(sensitivity IN ('public', 'workspace', 'sensitive')),
            PRIMARY KEY(session_id, task_id, stream),
            FOREIGN KEY(session_id, task_id)
                REFERENCES background_process_tasks(session_id, task_id),
            FOREIGN KEY(digest_algorithm, digest)
                REFERENCES cas_blobs(digest_algorithm, digest)
        ) STRICT;
        "#
    );
    transaction.execute_batch(&schema).map_err(map_sqlite)?;
    coding_tasks::initialize_coding_schema(&transaction)?;
    transaction
        .execute_batch(current_storage_schema_sql())
        .map_err(map_sqlite)?;
    transaction
        .execute_batch(v3_extension_schema_sql())
        .map_err(map_sqlite)?;
    transaction
        .execute_batch(session_delete_schema_sql())
        .map_err(map_sqlite)?;
    transaction
        .execute(
            "INSERT INTO storage_identity(singleton, runtime_store_id) VALUES (1, ?1)",
            [new_storage_identity(
                database_path.as_os_str().as_encoded_bytes(),
            )],
        )
        .map_err(map_sqlite)?;
    transaction
        .execute(
            "INSERT INTO runtime_sessions(session_id) VALUES (?1)",
            [session_id.as_str()],
        )
        .map_err(|error| match error {
            rusqlite::Error::SqliteFailure(ref code, _)
                if code.code == ErrorCode::ConstraintViolation =>
            {
                SqliteJournalError::SessionAlreadyExists {
                    session_id: session_id.clone(),
                }
            }
            other => map_sqlite(other),
        })?;
    transaction
        .execute(
            "INSERT INTO runtime_projection(session_id, revision, last_event_sequence) VALUES (?1, 0, 0)",
            [session_id.as_str()],
        )
        .map_err(map_sqlite)?;
    transaction.commit().map_err(map_sqlite)?;
    Ok(())
}

fn current_storage_schema_sql() -> &'static str {
    r#"
        CREATE TABLE storage_identity (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            runtime_store_id TEXT NOT NULL UNIQUE
                CHECK(length(runtime_store_id) = 64 AND runtime_store_id = lower(runtime_store_id))
        ) STRICT;
        CREATE TABLE cas_store_binding (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            store_id TEXT NOT NULL UNIQUE,
            layout_version INTEGER NOT NULL CHECK(layout_version > 0),
            digest_algorithm TEXT NOT NULL CHECK(digest_algorithm = 'sha256')
        ) STRICT;
        CREATE TABLE cas_blobs (
            digest_algorithm TEXT NOT NULL CHECK(digest_algorithm = 'sha256'),
            digest TEXT NOT NULL CHECK(length(digest) = 64 AND digest = lower(digest)),
            size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
            PRIMARY KEY(digest_algorithm, digest),
            UNIQUE(digest)
        ) STRICT;
        CREATE TABLE tool_output_artifacts (
            session_id TEXT NOT NULL,
            attempt_id TEXT NOT NULL,
            effect_id TEXT NOT NULL,
            stream TEXT NOT NULL CHECK(stream IN ('stdout', 'stderr')),
            digest_algorithm TEXT NOT NULL CHECK(digest_algorithm = 'sha256'),
            digest TEXT NOT NULL CHECK(length(digest) = 64 AND digest = lower(digest)),
            size_bytes INTEGER NOT NULL CHECK(size_bytes > 0 AND size_bytes <= 524288),
            head_bytes INTEGER NOT NULL CHECK(head_bytes >= 0),
            unavailable_bytes INTEGER NOT NULL CHECK(unavailable_bytes >= 0),
            media_type TEXT NOT NULL CHECK(media_type = 'text/plain'),
            sensitivity TEXT NOT NULL CHECK(sensitivity IN ('public', 'workspace', 'sensitive')),
            recorded_event_sequence INTEGER NOT NULL CHECK(recorded_event_sequence > 0),
            PRIMARY KEY(session_id, attempt_id, effect_id, stream),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id),
            FOREIGN KEY(session_id, recorded_event_sequence)
                REFERENCES execution_events(session_id, sequence),
            FOREIGN KEY(digest_algorithm, digest)
                REFERENCES cas_blobs(digest_algorithm, digest)
        ) STRICT;
        CREATE TABLE web_source_artifacts (
            session_id TEXT NOT NULL,
            attempt_id TEXT NOT NULL,
            effect_id TEXT NOT NULL,
            digest_algorithm TEXT NOT NULL CHECK(digest_algorithm = 'sha256'),
            digest TEXT NOT NULL CHECK(length(digest) = 64 AND digest = lower(digest)),
            size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0 AND size_bytes <= 67108864),
            source_json TEXT NOT NULL,
            recorded_event_sequence INTEGER NOT NULL CHECK(recorded_event_sequence > 0),
            PRIMARY KEY(session_id, attempt_id, effect_id),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id),
            FOREIGN KEY(session_id, recorded_event_sequence)
                REFERENCES execution_events(session_id, sequence),
            FOREIGN KEY(digest_algorithm, digest)
                REFERENCES cas_blobs(digest_algorithm, digest)
        ) STRICT;
        CREATE TABLE mcp_result_artifacts (
            session_id TEXT NOT NULL,
            attempt_id TEXT NOT NULL,
            effect_id TEXT NOT NULL,
            digest_algorithm TEXT NOT NULL CHECK(digest_algorithm = 'sha256'),
            digest TEXT NOT NULL CHECK(length(digest) = 64 AND digest = lower(digest)),
            size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0 AND size_bytes <= 67108864),
            source_json TEXT NOT NULL,
            sensitivity TEXT NOT NULL CHECK(sensitivity IN ('public', 'workspace', 'sensitive')),
            recorded_event_sequence INTEGER NOT NULL CHECK(recorded_event_sequence > 0),
            PRIMARY KEY(session_id, attempt_id, effect_id),
            FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id),
            FOREIGN KEY(session_id, recorded_event_sequence)
                REFERENCES execution_events(session_id, sequence),
            FOREIGN KEY(digest_algorithm, digest)
                REFERENCES cas_blobs(digest_algorithm, digest)
        ) STRICT;
        CREATE TABLE managed_mutations (
            session_id TEXT NOT NULL,
            mutation_id TEXT NOT NULL,
            prepared_command_id TEXT NOT NULL,
            workspace_id TEXT NOT NULL,
            relative_path_version INTEGER NOT NULL CHECK(relative_path_version > 0),
            relative_target TEXT NOT NULL,
            move_destination TEXT,
            operation TEXT NOT NULL CHECK(operation IN ('create', 'replace', 'delete', 'move')),
            expected_base_kind TEXT NOT NULL CHECK(expected_base_kind IN ('absent', 'existing')),
            platform_identity_version INTEGER,
            expected_platform_identity BLOB,
            expected_digest TEXT,
            expected_size_bytes INTEGER CHECK(expected_size_bytes >= 0),
            proposed_digest TEXT,
            proposed_permissions INTEGER CHECK(
                proposed_permissions IS NULL OR proposed_permissions BETWEEN 0 AND 511
            ),
            backup_digest TEXT,
            turn_id TEXT NOT NULL,
            attempt_id TEXT NOT NULL,
            tool_call_id TEXT NOT NULL,
            intent_digest TEXT NOT NULL,
            effect_id TEXT NOT NULL,
            CHECK (
                (expected_base_kind = 'absent'
                    AND platform_identity_version IS NULL
                    AND expected_platform_identity IS NULL
                    AND expected_digest IS NULL
                    AND expected_size_bytes IS NULL)
                OR
                (expected_base_kind = 'existing'
                    AND platform_identity_version IS NOT NULL
                    AND expected_platform_identity IS NOT NULL
                    AND expected_digest IS NOT NULL
                    AND expected_size_bytes IS NOT NULL)
            ),
            CHECK (
                (operation = 'create' AND move_destination IS NULL
                    AND expected_base_kind = 'absent'
                    AND proposed_digest IS NOT NULL AND backup_digest IS NULL)
                OR
                (operation = 'replace' AND expected_base_kind = 'existing'
                    AND proposed_digest IS NOT NULL
                    AND move_destination IS NULL
                    AND backup_digest IS NOT NULL AND backup_digest = expected_digest)
                OR
                (operation = 'delete' AND expected_base_kind = 'existing'
                    AND proposed_digest IS NULL
                    AND move_destination IS NULL
                    AND proposed_permissions IS NULL
                    AND backup_digest IS NOT NULL AND backup_digest = expected_digest)
                OR
                (operation = 'move' AND move_destination IS NOT NULL
                    AND move_destination <> relative_target
                    AND expected_base_kind = 'existing'
                    AND proposed_digest IS NULL
                    AND proposed_permissions IS NULL
                    AND backup_digest IS NOT NULL AND backup_digest = expected_digest)
            ),
            PRIMARY KEY(session_id, mutation_id),
            UNIQUE(session_id, effect_id),
            FOREIGN KEY(session_id, prepared_command_id)
                REFERENCES runtime_commands(session_id, command_id),
            FOREIGN KEY(proposed_digest) REFERENCES cas_blobs(digest),
            FOREIGN KEY(backup_digest) REFERENCES cas_blobs(digest)
        ) STRICT;
        CREATE TABLE mutation_blob_refs (
            session_id TEXT NOT NULL,
            mutation_id TEXT NOT NULL,
            role TEXT NOT NULL CHECK(role IN ('proposed', 'backup')),
            digest_algorithm TEXT NOT NULL CHECK(digest_algorithm = 'sha256'),
            digest TEXT NOT NULL,
            size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
            media_type TEXT NOT NULL,
            sensitivity TEXT NOT NULL CHECK(sensitivity IN ('public', 'workspace', 'sensitive')),
            PRIMARY KEY(session_id, mutation_id, role),
            FOREIGN KEY(session_id, mutation_id)
                REFERENCES managed_mutations(session_id, mutation_id),
            FOREIGN KEY(digest_algorithm, digest)
                REFERENCES cas_blobs(digest_algorithm, digest)
        ) STRICT;
        CREATE TABLE managed_mutation_phases (
            session_id TEXT NOT NULL,
            mutation_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL CHECK(ordinal > 0),
            phase TEXT NOT NULL CHECK(phase IN ('prepared', 'applied', 'finalized')),
            command_id TEXT NOT NULL,
            event_id TEXT NOT NULL UNIQUE,
            PRIMARY KEY(session_id, mutation_id, ordinal),
            FOREIGN KEY(session_id, mutation_id)
                REFERENCES managed_mutations(session_id, mutation_id),
            FOREIGN KEY(session_id, command_id)
                REFERENCES runtime_commands(session_id, command_id),
            FOREIGN KEY(event_id) REFERENCES execution_events(event_id)
        ) STRICT;
        "#
}

fn v3_extension_schema_sql() -> &'static str {
    r#"
    CREATE TABLE workspace_root_bindings (
        session_id TEXT NOT NULL,
        workspace_id TEXT NOT NULL,
        identity_schema_version INTEGER NOT NULL CHECK(identity_schema_version > 0),
        root_identity BLOB NOT NULL CHECK(length(root_identity) > 0 AND length(root_identity) <= 256),
        PRIMARY KEY(session_id, workspace_id),
        UNIQUE(session_id, identity_schema_version, root_identity),
        FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id)
    ) STRICT;
    CREATE TABLE checkpoint_workspace_bindings (
        checkpoint_id TEXT NOT NULL,
        session_id TEXT NOT NULL,
        workspace_id TEXT NOT NULL,
        PRIMARY KEY(checkpoint_id, workspace_id),
        FOREIGN KEY(checkpoint_id, session_id)
            REFERENCES checkpoints(checkpoint_id, session_id) ON DELETE CASCADE,
        FOREIGN KEY(session_id, workspace_id)
            REFERENCES workspace_root_bindings(session_id, workspace_id)
    ) STRICT;
    CREATE INDEX checkpoint_workspace_bindings_by_session
        ON checkpoint_workspace_bindings(session_id, checkpoint_id, workspace_id);
    "#
}

fn session_delete_schema_sql() -> &'static str {
    r#"
    CREATE TABLE pending_session_delete (
        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
        operation_id TEXT NOT NULL UNIQUE CHECK(length(operation_id) > 0),
        database_id TEXT NOT NULL
            CHECK(length(database_id) = 64 AND database_id = lower(database_id)),
        deleted_sessions_json TEXT NOT NULL,
        child_candidates_json TEXT NOT NULL,
        coding_roots_json TEXT NOT NULL,
        cas_candidates_json TEXT NOT NULL
    ) STRICT;
    "#
}

fn validate_database_header(connection: &Connection) -> Result<(), SqliteJournalError> {
    let application_id = pragma_i64(connection, "application_id")?;
    let observed =
        i32::try_from(application_id).map_err(|_| SqliteJournalError::CorruptDatabase {
            detail: "application_id is outside i32".to_owned(),
        })?;
    if observed != DATABASE_APPLICATION_ID {
        return Err(SqliteJournalError::UnsupportedDatabaseIdentity {
            observed,
            supported: DATABASE_APPLICATION_ID,
        });
    }
    let observed = database_schema_version(connection)?;
    if observed != DATABASE_SCHEMA_VERSION {
        return Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed,
            supported: DATABASE_SCHEMA_VERSION,
        });
    }
    Ok(())
}

pub(crate) fn validate_database_contract(
    connection: &Connection,
) -> Result<(), SqliteJournalError> {
    validate_database_header(connection)?;
    coding_tasks::validate_coding_schema(connection)?;
    let goal_boundary: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_goals')
             WHERE name = 'created_after_revision' AND type = 'INTEGER'
               AND [notnull] = 1 AND pk = 0)",
            [],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    if !goal_boundary {
        return Err(corrupt("Goal start revision column is missing or invalid"));
    }
    let pending_delete_sql = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'pending_session_delete'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    if pending_delete_sql.as_deref()
        != Some(session_delete_schema_sql().trim().trim_end_matches(';'))
    {
        return Err(corrupt(
            "pending Session delete table differs from the canonical schema",
        ));
    }
    let queue_index_sql = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'index'
             AND name = 'runtime_commands_by_started_queue' AND tbl_name = 'runtime_commands'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    if queue_index_sql.as_deref() != Some(QUEUED_INPUT_ACCEPTANCE_INDEX_SQL.trim_end_matches(';')) {
        return Err(corrupt(
            "queued input acceptance index is missing or differs from the canonical schema",
        ));
    }
    let attempt_index_sql = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'index'
             AND name = 'execution_events_by_attempt' AND tbl_name = 'execution_events'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    if attempt_index_sql.as_deref()
        != Some(EXECUTION_EVENTS_BY_ATTEMPT_INDEX_SQL.trim_end_matches(';'))
    {
        return Err(corrupt(
            "execution events attempt index is missing or differs from the canonical schema",
        ));
    }
    let _ = database_storage_identity(connection)?;
    let binding = connection
        .query_row(
            "SELECT store_id, layout_version, digest_algorithm
             FROM cas_store_binding WHERE singleton = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u16>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(map_sqlite)?;
    if let Some((store_id, layout, algorithm)) = binding
        && (codepursuit_core::Sha256Digest::from_lower_hex(&store_id).is_err()
            || layout != crate::CAS_LAYOUT_VERSION_V1
            || algorithm != crate::CAS_DIGEST_ALGORITHM_V1)
    {
        return Err(SqliteJournalError::CasStoreIdentityMismatch);
    }
    Ok(())
}

fn database_storage_identity(connection: &Connection) -> Result<String, SqliteJournalError> {
    let identity: String = connection
        .query_row(
            "SELECT runtime_store_id FROM storage_identity WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    codepursuit_core::Sha256Digest::from_lower_hex(&identity).map_err(|_| {
        SqliteJournalError::CorruptDatabase {
            detail: "Runtime storage identity is not a 64-byte lowercase SHA-256 token".to_owned(),
        }
    })?;
    Ok(identity)
}

fn database_path(connection: &Connection) -> Result<PathBuf, SqliteJournalError> {
    let path: String = connection
        .query_row(
            "SELECT file FROM pragma_database_list WHERE name = 'main'",
            [],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    if path.is_empty() {
        return Err(SqliteJournalError::Sqlite {
            detail: "SQLite main database has no filesystem path".to_owned(),
        });
    }
    Ok(PathBuf::from(path))
}

fn new_storage_identity(seed: &[u8]) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut hasher = Sha256::new();
    hasher.update(b"skein-runtime-storage-identity-v1");
    hasher.update(seed);
    hasher.update(std::process::id().to_be_bytes());
    hasher.update(NEXT.fetch_add(1, Ordering::Relaxed).to_be_bytes());
    hasher.update(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_be_bytes(),
    );
    let digest = hasher.finalize();
    let mut output = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn next_follow_up_queue_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("queue-{timestamp:x}-{:x}-{sequence:x}", std::process::id())
}

fn background_timestamp_milliseconds() -> Result<i64, SqliteJournalError> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| SqliteJournalError::Sqlite {
            detail: format!("system clock before Unix epoch: {error}"),
        })?
        .as_millis();
    i64::try_from(millis).map_err(|_| SqliteJournalError::Sqlite {
        detail: "system clock timestamp does not fit SQLite INTEGER".to_owned(),
    })
}

fn database_schema_version(connection: &Connection) -> Result<u32, SqliteJournalError> {
    let value = pragma_i64(connection, "user_version")?;
    u32::try_from(value).map_err(|_| SqliteJournalError::CorruptDatabase {
        detail: "negative or oversized SQLite user_version".to_owned(),
    })
}

fn projection_cursor(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<(Revision, EventSequence), SqliteJournalError> {
    let (revision, sequence): (i64, i64) = connection
        .query_row(
            "SELECT revision, last_event_sequence FROM runtime_projection WHERE session_id = ?1",
            [session_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(map_sqlite)?;
    Ok((
        Revision(from_sqlite_u64(revision, "projection revision")?),
        EventSequence(from_sqlite_u64(sequence, "projection sequence")?),
    ))
}

fn pragma_i64(connection: &Connection, name: &str) -> Result<i64, SqliteJournalError> {
    connection
        .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .map_err(map_sqlite)
}

fn pragma_string(connection: &Connection, name: &str) -> Result<String, SqliteJournalError> {
    connection
        .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .map_err(map_sqlite)
}

fn count_rows(
    connection: &Connection,
    table: &str,
    session_id: &SessionId,
) -> Result<u64, SqliteJournalError> {
    let value: i64 = connection
        .query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE session_id = ?1"),
            [session_id.as_str()],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    u64::try_from(value).map_err(|_| SqliteJournalError::CorruptDatabase {
        detail: format!("negative row count in {table}"),
    })
}

fn validate_foreign_keys(connection: &Connection) -> Result<(), SqliteJournalError> {
    let violation = connection
        .query_row("PRAGMA foreign_key_check", [], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .optional()
        .map_err(map_sqlite)?;
    if let Some((table, row_id, parent, constraint)) = violation {
        return Err(corrupt(format!(
            "foreign-key violation in {table} row {row_id:?} referencing {parent} constraint {constraint}"
        )));
    }
    Ok(())
}

const COMMAND_LEDGER_SQL: &str = "SELECT payload_json FROM semantic_ledger
    WHERE session_id = ?1 AND command_id = ?2 ORDER BY ordinal";

fn replay_local_history(
    connection: &Connection,
    initial: &SessionState,
    replay: Replay<'_>,
) -> Result<(Vec<ExecutionTransaction>, ReplayedRuntimeState), SqliteJournalError> {
    let session_id = initial.session_id();
    let exists = connection
        .query_row(
            "SELECT 1 FROM runtime_sessions WHERE session_id = ?1",
            [session_id.as_str()],
            |_| Ok(()),
        )
        .optional()
        .map_err(map_sqlite)?
        .is_some();
    if !exists {
        return Err(SqliteJournalError::SessionNotFound {
            session_id: session_id.clone(),
        });
    }

    let mut command_statement = connection
        .prepare(
            "SELECT command_id, base_revision, next_revision, event_count, ledger_count
             FROM runtime_commands WHERE session_id = ?1 ORDER BY next_revision",
        )
        .map_err(map_sqlite)?;
    let command_rows = command_statement
        .query_map([session_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .map_err(map_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sqlite)?;
    drop(command_statement);

    let mut events_statement = connection
        .prepare(
            "SELECT sequence, event_id, turn_id, timestamp_milliseconds, timestamp_source,
                    public_event_schema_major, public_event_schema_minor,
                    public_digest_input_version, public_event_json, payload_json
             FROM execution_events
             WHERE session_id = ?1 AND command_id = ?2 ORDER BY ordinal",
        )
        .map_err(map_sqlite)?;
    let mut ledger_statement = connection.prepare(COMMAND_LEDGER_SQL).map_err(map_sqlite)?;
    let mut digest = match replay {
        Replay::Capture(digest) => Some(digest),
        Replay::Recheck(checked) => {
            if checked.initial == *initial
                && checked.matches(&command_rows, &mut events_statement, &mut ledger_statement)?
            {
                return Ok((checked.records, checked.state));
            }
            None
        }
        Replay::Normal => None,
    };
    let mut records = Vec::with_capacity(command_rows.len());
    let mut proposals = ProposalMap::new();
    for (command, base, next, event_count, ledger_count) in command_rows {
        let command_id = CommandId::new(command).map_err(|error| corrupt(error.to_string()))?;
        let base_revision = Revision(from_sqlite_u64(base, "base_revision")?);
        let next_revision = Revision(from_sqlite_u64(next, "next_revision")?);
        let events = load_events(
            &mut events_statement,
            session_id,
            &command_id,
            &mut proposals,
            digest.as_deref_mut(),
        )?;
        let ledger = load_ledger(
            &mut ledger_statement,
            session_id,
            &command_id,
            &proposals,
            ledger_count,
            digest.as_deref_mut(),
        )?;
        if usize_from_sqlite(event_count, "event_count")? != events.len()
            || usize_from_sqlite(ledger_count, "ledger_count")? != ledger.len()
        {
            return Err(corrupt(format!(
                "command {} row counts do not match child rows",
                command_id.as_str()
            )));
        }
        records.push(ExecutionTransaction::new(
            command_id,
            base_revision,
            next_revision,
            events,
            ledger,
        ));
    }
    #[cfg(test)]
    resume::REPLAYS.set(resume::REPLAYS.get() + 1);
    let state = replay_records(initial, &records)?;
    Ok((records, state))
}

fn load_database_state(
    connection: &Connection,
    initial: &SessionState,
) -> Result<LoadedDatabaseState, SqliteJournalError> {
    load_database_state_with_replay(connection, initial, Replay::Normal)
}

fn load_database_state_with_replay(
    connection: &Connection,
    initial: &SessionState,
    replay: Replay<'_>,
) -> Result<LoadedDatabaseState, SqliteJournalError> {
    let session_id = initial.session_id();
    let (records, ReplayedRuntimeState { projection, ledger }) =
        replay_local_history(connection, initial, replay)?;
    let (stored_revision, stored_sequence): (i64, i64) = connection
        .query_row(
            "SELECT revision, last_event_sequence FROM runtime_projection WHERE session_id = ?1",
            [session_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(map_sqlite)?;
    let invalid_goal_start: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM session_goals WHERE session_id = ?1
             AND (typeof(created_after_revision) <> 'integer'
                OR created_after_revision NOT BETWEEN 0 AND ?2))",
            params![session_id.as_str(), stored_revision],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    if invalid_goal_start {
        return Err(corrupt(
            "Goal start revision is outside the Session history",
        ));
    }
    let stored_revision = Revision(from_sqlite_u64(stored_revision, "projection revision")?);
    let last_sequence = EventSequence(from_sqlite_u64(
        stored_sequence,
        "projection last sequence",
    )?);
    let replay_sequence = records
        .last()
        .and_then(|transaction| transaction.events().last())
        .map_or(EventSequence(0), ExecutionEventRecord::sequence);
    if projection.revision() != stored_revision || replay_sequence != last_sequence {
        return Err(corrupt(format!(
            "projection cursor ({}, {}) does not match replay ({}, {})",
            stored_revision.0,
            last_sequence.0,
            projection.revision().0,
            replay_sequence.0
        )));
    }
    validate_managed_mutation_state(connection, session_id, &projection, &records)?;
    let mut effective_ledger = load_inherited_ledger(connection, session_id)?;
    if effective_ledger.entries.is_empty() {
        effective_ledger.entries = ledger;
    } else {
        effective_ledger.entries.extend(ledger);
    }
    Ok(LoadedDatabaseState {
        records,
        projection,
        effective_ledger,
        last_sequence,
    })
}

#[derive(Default)]
struct EffectiveLedger {
    entries: Vec<SemanticLedgerEntry>,
    // Each inherited Session contributes one nonempty segment. Its Turn IDs
    // can recur in another Session. Guidance shares the ID of its own Turn.
    inherited_session_ends: Vec<usize>,
}

impl EffectiveLedger {
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn user_requests(&self) -> impl Iterator<Item = (usize, &TurnId, &str, &[InputAttachment])> {
        let mut ends = self.inherited_session_ends.iter().copied().peekable();
        let mut seen = HashSet::new();
        self.entries
            .iter()
            .enumerate()
            .filter_map(move |(index, entry)| {
                if ends.next_if_eq(&index).is_some() {
                    seen.clear();
                }
                let SemanticLedgerEntry::UserInputAccepted {
                    turn_id,
                    source,
                    input,
                    attachments,
                } = entry
                else {
                    return None;
                };
                if !seen.insert(turn_id) || *source != TurnInputSource::User {
                    return None;
                }
                Some((index, turn_id, input.as_str(), attachments.as_slice()))
            })
    }
}

fn load_inherited_ledger(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<EffectiveLedger, SqliteJournalError> {
    let lineage = load_session_header(connection, session_id)?.lineage;
    let Some(lineage) = lineage else {
        return Ok(EffectiveLedger::default());
    };
    let frontier = inherited_ledger_frontier(connection, &lineage)?;
    load_effective_ledger_prefix(connection, lineage.parent_session_id(), frontier)
}

fn inherited_ledger_frontier(
    connection: &Connection,
    lineage: &SessionLineage,
) -> Result<usize, SqliteJournalError> {
    let ledger_entry_count = connection
        .query_row(
            "SELECT ledger_entry_count FROM checkpoints
             WHERE checkpoint_id = ?1 AND session_id = ?2",
            params![
                lineage.parent_checkpoint_id().as_str(),
                lineage.parent_session_id().as_str()
            ],
            |row| row.get::<_, i64>(0),
        )
        .map_err(map_sqlite)?;
    usize_from_sqlite(ledger_entry_count, "checkpoint ledger frontier")
}

fn load_effective_ledger_prefix(
    connection: &Connection,
    session_id: &SessionId,
    frontier: usize,
) -> Result<EffectiveLedger, SqliteJournalError> {
    if frontier == 0 {
        return Ok(EffectiveLedger::default());
    }
    let lineage = load_session_header(connection, session_id)?.lineage;
    let mut inherited = EffectiveLedger::default();
    let mut local_frontier = frontier;
    if let Some(lineage) = lineage {
        let parent_frontier = inherited_ledger_frontier(connection, &lineage)?;
        // A newer fork may shorten the prefix originally inherited here.
        inherited = load_effective_ledger_prefix(
            connection,
            lineage.parent_session_id(),
            frontier.min(parent_frontier),
        )?;
        local_frontier = frontier.saturating_sub(parent_frontier);
    }
    if local_frontier != 0 {
        inherited.entries.extend(load_local_ledger_prefix(
            connection,
            session_id,
            local_frontier,
        )?);
        inherited.inherited_session_ends.push(inherited.len());
    }
    Ok(inherited)
}

const ANCESTRY_COMMANDS_SQL: &str = "SELECT command_id, ledger_count FROM runtime_commands
    WHERE session_id = ?1 ORDER BY next_revision";
// Missing or malformed identity fields remain the ledger codec's error; only
// selected entries can request their omitted Tool proposals from event history.
const ANCESTRY_LEDGER_SQL: &str = "SELECT payload_json,
    CASE WHEN json_valid(payload_json)
        AND json_extract(payload_json, '$.kind') IN
            ('CanonicalToolIntentRecorded', 'ToolProposalRejected')
        THEN CAST(json_extract(payload_json, '$.payload.attempt_id') AS TEXT) END,
    CASE WHEN json_valid(payload_json)
        AND json_extract(payload_json, '$.kind') IN
            ('CanonicalToolIntentRecorded', 'ToolProposalRejected')
        THEN CAST(json_extract(payload_json, '$.payload.tool_call_id') AS TEXT) END
    FROM semantic_ledger WHERE session_id = ?1 AND command_id = ?2
    ORDER BY ordinal LIMIT ?3";
const ANCESTRY_EVENT_END_SQL: &str = "SELECT sequence FROM execution_events
    WHERE session_id = ?1 AND command_id = ?2 ORDER BY ordinal DESC LIMIT 1";
const ANCESTRY_PROPOSALS_SQL: &str = "SELECT sequence,
    CASE json_extract(payload_json, '$.kind')
        WHEN 'ToolProposalRecorded' THEN CAST(json_extract(payload_json,
            '$.payload.proposal.tool_call_id') AS TEXT)
        ELSE CAST(json_extract(payload_json, '$.payload.tool_call_id') AS TEXT) END
    FROM execution_events
    WHERE session_id = ?1 AND json_extract(payload_json, '$.payload.attempt_id') = ?2
        AND sequence <= ?3
        AND json_extract(payload_json, '$.kind') IN ('ToolProposalRecorded', 'HookIntentRecorded')
    ORDER BY sequence";
const ANCESTRY_EVENT_SQL: &str = "SELECT payload_json FROM execution_events
    WHERE session_id = ?1 AND sequence = ?2";

fn load_local_ledger_prefix(
    connection: &Connection,
    session_id: &SessionId,
    frontier: usize,
) -> Result<Vec<SemanticLedgerEntry>, SqliteJournalError> {
    let mut statement = connection
        .prepare(ANCESTRY_COMMANDS_SQL)
        .map_err(map_sqlite)?;
    let mut commands = statement.query([session_id.as_str()]).map_err(map_sqlite)?;
    let mut payloads = Vec::new();
    let mut needed = HashMap::<String, HashSet<String>>::new();
    let mut remaining = frontier;
    let last_command = loop {
        let row = commands
            .next()
            .map_err(map_sqlite)?
            .ok_or_else(|| corrupt("checkpoint ledger frontier exceeds parent history"))?;
        let command_id: String = row.get(0).map_err(map_sqlite)?;
        let count = usize_from_sqlite(row.get(1).map_err(map_sqlite)?, "command ledger count")?;
        let take = remaining.min(count);
        if take == 0 {
            continue;
        }

        let mut ledger_statement = connection
            .prepare(ANCESTRY_LEDGER_SQL)
            .map_err(map_sqlite)?;
        let rows = ledger_statement
            .query_map(
                params![
                    session_id.as_str(),
                    command_id,
                    to_sqlite_usize(take, "ancestor ledger prefix")?
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .map_err(map_sqlite)?;
        let mut loaded = 0;
        for row in rows {
            let (payload, attempt, call) = row.map_err(map_sqlite)?;
            if let (Some(attempt), Some(call)) = (attempt, call) {
                needed.entry(attempt).or_default().insert(call);
            }
            payloads.push(payload);
            loaded += 1;
        }
        if loaded != take {
            return Err(corrupt("checkpoint ledger frontier exceeds parent history"));
        }
        remaining -= loaded;
        if remaining == 0 {
            break command_id;
        }
    };
    drop(commands);
    drop(statement);

    let mut proposals = ProposalMap::new();
    if !needed.is_empty() {
        let last_sequence: i64 = connection
            .query_row(
                ANCESTRY_EVENT_END_SQL,
                params![session_id.as_str(), last_command],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
        let mut proposal_statement = connection
            .prepare(ANCESTRY_PROPOSALS_SQL)
            .map_err(map_sqlite)?;
        let mut event_statement = connection.prepare(ANCESTRY_EVENT_SQL).map_err(map_sqlite)?;
        for (attempt, calls) in needed {
            let rows = proposal_statement
                .query_map(
                    params![session_id.as_str(), attempt, last_sequence],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .map_err(map_sqlite)?;
            for row in rows {
                let (sequence, call) = row.map_err(map_sqlite)?;
                if !call.as_ref().is_some_and(|call| calls.contains(call)) {
                    continue;
                }
                let payload: String = event_statement
                    .query_row(params![session_id.as_str(), sequence], |row| row.get(0))
                    .map_err(map_sqlite)?;
                #[cfg(test)]
                ancestry_tests::count_event_decode(&payload);
                let event = decode_event(&payload).map_err(|error| SqliteJournalError::Codec {
                    detail: error.to_string(),
                })?;
                match event {
                    codepursuit_core::ReducerEvent::ToolProposalRecorded {
                        attempt_id,
                        proposal,
                    } => {
                        proposals.insert((attempt_id, proposal.tool_call_id().clone()), proposal);
                    }
                    codepursuit_core::ReducerEvent::HookIntentRecorded {
                        attempt_id,
                        intent,
                        ..
                    } => {
                        let proposal = hook_intent_proposal(&intent).map_err(|error| {
                            SqliteJournalError::Codec {
                                detail: error.to_string(),
                            }
                        })?;
                        proposals.insert((attempt_id, proposal.tool_call_id().clone()), proposal);
                    }
                    _ => unreachable!("proposal query selects only proposal and Hook events"),
                }
            }
        }
    }

    payloads
        .into_iter()
        .map(|payload| {
            #[cfg(test)]
            ancestry_tests::count_ledger_decode(&payload);
            decode_ledger(&payload, &proposals).map_err(|error| SqliteJournalError::Codec {
                detail: error.to_string(),
            })
        })
        .collect()
}

fn load_local_ledger_entries(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Vec<SemanticLedgerEntry>, SqliteJournalError> {
    let proposals = load_proposal_index(connection, session_id)?;
    let mut statement = connection
        .prepare(
            "SELECT ledger.payload_json
             FROM semantic_ledger AS ledger
             JOIN runtime_commands AS command
               ON command.session_id = ledger.session_id
              AND command.command_id = ledger.command_id
             WHERE ledger.session_id = ?1
             ORDER BY command.next_revision, ledger.ordinal",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map([session_id.as_str()], |row| row.get::<_, String>(0))
        .map_err(map_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sqlite)?;
    rows.into_iter()
        .map(|payload| {
            #[cfg(test)]
            ancestry_tests::count_ledger_decode(&payload);
            decode_ledger(&payload, &proposals).map_err(|error| SqliteJournalError::Codec {
                detail: error.to_string(),
            })
        })
        .collect()
}

fn selection_blob_references(
    selection: &InputAttachmentSelection,
) -> impl Iterator<Item = &CasBlobReferenceV1> {
    selection
        .material_source()
        .map(|(blob, _)| blob)
        .into_iter()
        .chain(
            selection
                .fixed_image_source()
                .into_iter()
                .flat_map(|(blob, origin)| [blob, &origin.original_blob]),
        )
}

fn attachment_blob_references(
    attachment: &InputAttachment,
) -> impl Iterator<Item = &CasBlobReferenceV1> {
    std::iter::once(attachment.blob()).chain(
        attachment
            .image_origin()
            .map(|origin| &origin.original_blob),
    )
}

fn cas_attachment_references(
    connection: &Connection,
) -> Result<std::collections::BTreeSet<codepursuit_core::Sha256Digest>, SqliteJournalError> {
    let mut references = std::collections::BTreeSet::new();
    let session_ids = connection
        .prepare("SELECT session_id FROM runtime_sessions ORDER BY session_id")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(map_sqlite)?;
    for session_id in session_ids {
        let session_id = SessionId::new(session_id).map_err(|error| corrupt(error.to_string()))?;
        references.extend(
            load_input_materials(connection, &session_id)?
                .into_iter()
                .map(|item| item.source_blob.digest().clone()),
        );
        for selection in load_durable_input_selections(connection, &session_id)? {
            references
                .extend(selection_blob_references(&selection).map(|blob| blob.digest().clone()));
        }
        let mut ledger = load_inherited_ledger(connection, &session_id)?.entries;
        ledger.extend(load_local_ledger_entries(connection, &session_id)?);
        for entry in ledger {
            match entry {
                SemanticLedgerEntry::UserInputAccepted { attachments, .. } => {
                    references.extend(
                        attachments
                            .iter()
                            .flat_map(attachment_blob_references)
                            .map(|blob| blob.digest().clone()),
                    );
                }
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted { outcome, .. } => {
                    add_tool_outcome_image_digests(&outcome, &mut references)?;
                }
                _ => {}
            }
        }
        let mut queue_statement = connection
            .prepare(
                "SELECT attachments_json FROM follow_up_queue
                 WHERE session_id = ?1 ORDER BY ordinal",
            )
            .map_err(map_sqlite)?;
        let queue_rows = queue_statement
            .query_map([session_id.as_str()], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        for attachments_json in queue_rows {
            let (_, captured) = decode_follow_up_queue_attachments(&attachments_json)?;
            references.extend(
                captured
                    .iter()
                    .flat_map(attachment_blob_references)
                    .map(|blob| blob.digest().clone()),
            );
        }
        for row in load_recovered_rows(connection, &session_id)? {
            references.extend(
                row.canonical
                    .captured_attachments
                    .iter()
                    .flat_map(attachment_blob_references)
                    .map(|blob| blob.digest().clone()),
            );
            if let Some(submission) = row.submission {
                references.extend(
                    submission
                        .captured_attachments
                        .iter()
                        .flat_map(attachment_blob_references)
                        .map(|blob| blob.digest().clone()),
                );
            }
        }
        add_effect_event_image_digests(connection, &session_id, &mut references)?;
    }
    Ok(references)
}

fn load_durable_input_selections(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Vec<InputAttachmentSelection>, SqliteJournalError> {
    let mut selections = load_input_draft(connection, session_id)?
        .map(|draft| draft.attachments)
        .unwrap_or_default();
    let mut statement = connection
        .prepare(
            "SELECT attachments_json FROM follow_up_queue WHERE session_id = ?1 ORDER BY ordinal",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map([session_id.as_str()], |row| row.get::<_, String>(0))
        .map_err(map_sqlite)?;
    for row in rows {
        let (queue_selections, _) = decode_follow_up_queue_attachments(&row.map_err(map_sqlite)?)?;
        selections.extend(queue_selections);
    }
    for input in load_recovered_inputs(connection, session_id)? {
        selections.extend(input.attachments);
    }
    if let Some(edit) = load_recovery_edit(connection, session_id)? {
        let original = load_recovered_input(connection, session_id, &edit.recovery_id)?;
        if original.as_ref().map(|input| input.version) != Some(edit.base_version) {
            return Err(corrupt("recovery edit has no matching canonical input"));
        }
        selections.extend(edit.attachments);
    }
    Ok(selections)
}

fn material_references(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<
    std::collections::BTreeMap<Sha256Digest, (CasBlobReferenceV1, Vec<InputAttachmentSelection>)>,
    SqliteJournalError,
> {
    let mut references = std::collections::BTreeMap::new();
    for item in load_input_materials(connection, session_id)? {
        references
            .entry(item.source_blob.digest().clone())
            .or_insert((item.source_blob, Vec::new()));
    }
    for selection in load_durable_input_selections(connection, session_id)? {
        let Some((blob, _)) = selection.material_source() else {
            continue;
        };
        let entry = references
            .entry(blob.digest().clone())
            .or_insert_with(|| (blob.clone(), Vec::new()));
        if entry.0.size_bytes() != blob.size_bytes() {
            return Err(corrupt("material references have conflicting sizes"));
        }
        entry.1.push(selection);
    }
    Ok(references)
}

fn validate_material_bytes(
    bytes: &[u8],
    selections: &[InputAttachmentSelection],
) -> Result<(), SqliteJournalError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| corrupt(format!("material is not UTF-8: {error}")))?;
    if text.contains('\0') {
        return Err(corrupt("material contains NUL"));
    }
    for selection in selections {
        selection
            .validate_material_text(text)
            .map_err(|error| corrupt(error.to_string()))?;
    }
    Ok(())
}

fn validate_material_references(
    connection: &Connection,
    session_id: &SessionId,
    store: &CasStore,
) -> Result<(), SqliteJournalError> {
    for (_, (blob, selections)) in material_references(connection, session_id)? {
        let bytes = store.read_reference(&blob)?;
        validate_material_bytes(&bytes, &selections)?;
    }
    Ok(())
}

fn load_input_draft(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Option<SessionInputDraft>, SqliteJournalError> {
    let stored = connection.query_row(
        "SELECT version, input, attachments_json FROM session_input_drafts WHERE session_id = ?1",
        [session_id.as_str()],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
    ).optional().map_err(map_sqlite)?;
    let Some((version, input, attachments_json)) = stored else {
        return Ok(None);
    };
    let attachments = decode_input_draft_attachments(&attachments_json)?;
    if input.is_empty() && attachments.is_empty() {
        return Ok(None);
    }
    Ok(Some(SessionInputDraft {
        version: from_sqlite_u64(version, "input draft version")?,
        input,
        attachments,
    }))
}

fn decode_input_draft_attachments(
    attachments_json: &str,
) -> Result<Vec<InputAttachmentSelection>, SqliteJournalError> {
    serde_json::from_str::<Vec<StoredFollowUpAttachmentV1>>(attachments_json)
        .map_err(|error| SqliteJournalError::Codec {
            detail: format!("Session input draft attachments are invalid: {error}"),
        })?
        .into_iter()
        .map(InputAttachmentSelection::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| SqliteJournalError::Codec {
            detail: format!("Session input draft attachment is invalid: {error}"),
        })
}

fn decode_input_material(
    material_id: String,
    blob_json: String,
) -> Result<LocalInputMaterial, SqliteJournalError> {
    InputAttachmentPath::material(&material_id, 1).map_err(|error| corrupt(error.to_string()))?;
    let stored: StoredCasBlobReferenceV2 = serde_json::from_str(&blob_json)
        .map_err(|error| corrupt(format!("input material reference is invalid: {error}")))?;
    let source_blob = stored
        .decode()
        .map_err(|error| corrupt(error.to_string()))?;
    if source_blob.media_type() != "text/plain"
        || source_blob.size_bytes() == 0
        || source_blob.size_bytes() > MAX_INPUT_MATERIAL_BYTES as u64
    {
        return Err(corrupt(
            "input material must refer to bounded nonempty text",
        ));
    }
    Ok(LocalInputMaterial {
        material_id,
        source_blob,
    })
}

fn load_input_material(
    connection: &Connection,
    session_id: &SessionId,
    material_id: &str,
) -> Result<Option<LocalInputMaterial>, SqliteJournalError> {
    connection.query_row(
        "SELECT source_blob_json FROM session_input_materials WHERE session_id = ?1 AND material_id = ?2",
        params![session_id.as_str(), material_id],
        |row| row.get::<_, String>(0),
    ).optional().map_err(map_sqlite)?.map(|json| decode_input_material(material_id.to_owned(), json)).transpose()
}

fn load_input_materials(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Vec<LocalInputMaterial>, SqliteJournalError> {
    let mut statement = connection.prepare(
        "SELECT material_id, source_blob_json FROM session_input_materials WHERE session_id = ?1 ORDER BY material_id"
    ).map_err(map_sqlite)?;
    let materials = statement
        .query_map([session_id.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(map_sqlite)?
        .map(|row| {
            let (id, json) = row.map_err(map_sqlite)?;
            decode_input_material(id, json)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if materials.len() > MAX_INPUT_MATERIALS
        || materials
            .iter()
            .map(|item| item.source_blob.size_bytes())
            .sum::<u64>()
            > MAX_INPUT_MATERIAL_BYTES as u64
    {
        return Err(corrupt("input material collection exceeds its capacity"));
    }
    Ok(materials)
}

struct RecoveredInputRow {
    canonical: RecoveredInput,
    payload: String,
    submission: Option<InputSubmission>,
}

fn decode_recovered_row(
    id: String,
    version: i64,
    input: String,
    payload: String,
    submission_json: Option<String>,
) -> Result<RecoveredInputRow, SqliteJournalError> {
    let canonical = decode_recovered_input(id, version, input, &payload)?;
    let submission = submission_json
        .as_deref()
        .map(|json| {
            check_recovered_record_size(&canonical, &payload, json)?;
            decode_input_submission(&canonical.recovery_id, canonical.version, json)
        })
        .transpose()?;
    Ok(RecoveredInputRow {
        canonical,
        payload,
        submission,
    })
}

fn load_recovered_row(
    connection: &Connection,
    session_id: &SessionId,
    recovery_id: &str,
) -> Result<Option<RecoveredInputRow>, SqliteJournalError> {
    connection.query_row(
        "SELECT version, input, payload_json, submission_json FROM recovered_inputs WHERE session_id = ?1 AND recovery_id = ?2",
        params![session_id.as_str(), recovery_id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?)),
    ).optional().map_err(map_sqlite)?.map(|(version, input, payload, submission)| {
        decode_recovered_row(recovery_id.to_owned(), version, input, payload, submission)
    }).transpose()
}

fn load_recovered_input(
    connection: &Connection,
    session_id: &SessionId,
    recovery_id: &str,
) -> Result<Option<RecoveredInput>, SqliteJournalError> {
    Ok(
        load_recovered_row(connection, session_id, recovery_id)?.map(|row| match row.submission {
            Some(submission) => project_submission(row.canonical, &submission),
            None => row.canonical,
        }),
    )
}

fn recovery_edit_binding(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Option<(String, u64)>, SqliteJournalError> {
    connection
        .query_row(
            "SELECT recovery_id, base_version FROM session_recovery_edits WHERE session_id = ?1",
            [session_id.as_str()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(map_sqlite)?
        .map(|(id, version)| Ok((id, from_sqlite_u64(version, "recovery edit base version")?)))
        .transpose()
}

fn load_recovery_edit(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Option<RecoveryEditSnapshot>, SqliteJournalError> {
    let row = connection.query_row(
        "SELECT recovery_id, base_version, edit_version, input, attachments_json FROM session_recovery_edits WHERE session_id = ?1",
        [session_id.as_str()],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?, row.get::<_, String>(3)?, row.get::<_, String>(4)?)),
    ).optional().map_err(map_sqlite)?;
    row.map(
        |(recovery_id, base_version, edit_version, input, attachments_json)| {
            Ok(RecoveryEditSnapshot {
                recovery_id,
                base_version: from_sqlite_u64(base_version, "recovery edit base version")?,
                edit_version: from_sqlite_u64(edit_version, "recovery edit version")?,
                input,
                attachments: decode_input_draft_attachments(&attachments_json)?,
            })
        },
    )
    .transpose()
}

fn clear_recovery_edit(
    connection: &Connection,
    session_id: &SessionId,
    recovery_id: &str,
    base_version: u64,
) -> Result<(), SqliteJournalError> {
    connection.execute(
        "DELETE FROM session_recovery_edits WHERE session_id = ?1 AND recovery_id = ?2 AND base_version = ?3",
        params![session_id.as_str(), recovery_id, to_sqlite_u64(base_version, "recovery edit base version")?],
    ).map_err(map_sqlite)?;
    Ok(())
}

fn load_recovered_rows(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Vec<RecoveredInputRow>, SqliteJournalError> {
    let mut statement = connection.prepare(
        "SELECT recovery_id, version, input, payload_json, submission_json FROM recovered_inputs WHERE session_id = ?1 ORDER BY ordinal",
    ).map_err(map_sqlite)?;
    let rows = statement
        .query_map([session_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(map_sqlite)?;
    rows.map(|row| {
        let (id, version, input, payload, submission) = row.map_err(map_sqlite)?;
        decode_recovered_row(id, version, input, payload, submission)
    })
    .collect()
}

fn load_recovered_inputs(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Vec<RecoveredInput>, SqliteJournalError> {
    Ok(load_recovered_rows(connection, session_id)?
        .into_iter()
        .map(|row| match row.submission {
            Some(submission) => project_submission(row.canonical, &submission),
            None => row.canonical,
        })
        .collect())
}

fn add_effect_event_image_digests(
    connection: &Connection,
    session_id: &SessionId,
    references: &mut std::collections::BTreeSet<codepursuit_core::Sha256Digest>,
) -> Result<(), SqliteJournalError> {
    let mut statement = connection
        .prepare(
            "SELECT payload_json FROM execution_events
             WHERE session_id = ?1 ORDER BY sequence",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map([session_id.as_str()], |row| row.get::<_, String>(0))
        .map_err(map_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sqlite)?;
    for payload in rows {
        if let codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
            result: Some(result),
            ..
        } = decode_event(&payload).map_err(|error| SqliteJournalError::Codec {
            detail: error.to_string(),
        })? {
            add_tool_result_image_digests(&result, references)?;
        }
    }
    Ok(())
}

fn add_tool_outcome_image_digests(
    outcome: &codepursuit_protocol::CanonicalToolOutcome,
    references: &mut std::collections::BTreeSet<codepursuit_core::Sha256Digest>,
) -> Result<(), SqliteJournalError> {
    match outcome {
        codepursuit_protocol::CanonicalToolOutcome::Effect(effect) => {
            if let Some(result) = effect.result.as_ref() {
                add_tool_result_image_digests(result, references)?;
            }
        }
        codepursuit_protocol::CanonicalToolOutcome::Effects(effects) => {
            for disposition in effects.effects() {
                if let codepursuit_protocol::EffectDisposition::Observed(effect) = disposition
                    && let Some(result) = effect.result.as_ref()
                {
                    add_tool_result_image_digests(result, references)?;
                }
            }
        }
        codepursuit_protocol::CanonicalToolOutcome::NotExecuted(_) => {}
    }
    Ok(())
}

fn add_tool_result_image_digests(
    result: &ToolResult,
    references: &mut std::collections::BTreeSet<codepursuit_core::Sha256Digest>,
) -> Result<(), SqliteJournalError> {
    for image in result.image_references() {
        references.insert(
            tool_image_cas_reference(image, result.sensitivity())?
                .digest()
                .clone(),
        );
    }
    Ok(())
}

fn tool_image_cas_reference(
    reference: &ToolImageReference,
    sensitivity: ToolResultSensitivity,
) -> Result<CasBlobReferenceV1, SqliteJournalError> {
    if reference.size_bytes == 0
        || reference.size_bytes > MAX_TOOL_IMAGE_BYTES as u64
        || !matches!(
            reference.media_type.as_str(),
            "image/png" | "image/jpeg" | "image/webp"
        )
    {
        return Err(SqliteJournalError::ToolImageReferenceInvalid {
            detail: "image size or MIME type is outside its bounded contract".to_owned(),
        });
    }
    let digest = Sha256Digest::from_lower_hex(&reference.digest).map_err(|_| {
        SqliteJournalError::ToolImageReferenceInvalid {
            detail: "image digest is not lowercase SHA-256".to_owned(),
        }
    })?;
    let cas_sensitivity = match sensitivity {
        ToolResultSensitivity::Public | ToolResultSensitivity::Workspace => {
            CasSensitivity::Workspace
        }
        ToolResultSensitivity::Sensitive => CasSensitivity::Sensitive,
    };
    CasBlobReferenceV1::new(
        digest,
        reference.size_bytes,
        reference.media_type.clone(),
        cas_sensitivity,
    )
    .map_err(|error| SqliteJournalError::ToolImageReferenceInvalid {
        detail: error.to_string(),
    })
}

fn load_proposal_index(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<ProposalMap, SqliteJournalError> {
    let mut statement = connection
        .prepare(
            "SELECT payload_json FROM execution_events
             WHERE session_id = ?1 ORDER BY sequence",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map([session_id.as_str()], |row| row.get::<_, String>(0))
        .map_err(map_sqlite)?;
    let mut proposals = ProposalMap::new();
    for row in rows {
        let payload = row.map_err(map_sqlite)?;
        #[cfg(test)]
        ancestry_tests::count_event_decode(&payload);
        let event = decode_event(&payload).map_err(|error| SqliteJournalError::Codec {
            detail: error.to_string(),
        })?;
        match event {
            codepursuit_core::ReducerEvent::ToolProposalRecorded {
                attempt_id,
                proposal,
            } => {
                proposals.insert((attempt_id, proposal.tool_call_id().clone()), proposal);
            }
            codepursuit_core::ReducerEvent::HookIntentRecorded {
                attempt_id, intent, ..
            } => {
                let proposal =
                    hook_intent_proposal(&intent).map_err(|error| SqliteJournalError::Codec {
                        detail: error.to_string(),
                    })?;
                proposals.insert((attempt_id, proposal.tool_call_id().clone()), proposal);
            }
            _ => {}
        }
    }
    Ok(proposals)
}

#[derive(Debug, PartialEq, Eq)]
struct StoredMutationRow {
    prepared_command_id: String,
    workspace_id: String,
    relative_path_version: i64,
    relative_target: String,
    move_destination: Option<String>,
    operation: String,
    expected_base_kind: String,
    platform_identity_version: Option<i64>,
    expected_platform_identity: Option<Vec<u8>>,
    expected_digest: Option<String>,
    expected_size_bytes: Option<i64>,
    proposed_digest: Option<String>,
    proposed_permissions: Option<i64>,
    backup_digest: Option<String>,
    turn_id: String,
    attempt_id: String,
    tool_call_id: String,
    intent_digest: String,
    effect_id: String,
}

fn validate_managed_mutation_state(
    connection: &Connection,
    session_id: &SessionId,
    projection: &SessionState,
    records: &[ExecutionTransaction],
) -> Result<(), SqliteJournalError> {
    let expected_mutations = projection.managed_mutations();
    let expected_phase_count = expected_mutations
        .iter()
        .map(
            |record| match projection.managed_mutation_phase(record.mutation_id()) {
                Some(codepursuit_core::ManagedMutationPhase::Prepared) => 1_u64,
                Some(codepursuit_core::ManagedMutationPhase::Applied) => 2,
                Some(codepursuit_core::ManagedMutationPhase::Finalized) => 3,
                None => 0,
            },
        )
        .sum::<u64>();
    if count_rows(connection, "managed_mutations", session_id)?
        != u64::try_from(expected_mutations.len()).expect("mutation count fits u64")
        || count_rows(connection, "managed_mutation_phases", session_id)? != expected_phase_count
    {
        return Err(corrupt(
            "managed mutation and phase row counts do not match replay",
        ));
    }
    let expected_reference_count = expected_mutations
        .iter()
        .map(|record| {
            usize::from(record.proposed().is_some()) + usize::from(record.backup().is_some())
        })
        .sum::<usize>();
    if count_rows(connection, "mutation_blob_refs", session_id)?
        != u64::try_from(expected_reference_count).expect("reference count fits u64")
    {
        return Err(corrupt(
            "managed mutation reference row count does not match replay",
        ));
    }

    for record in expected_mutations {
        let stored = connection
            .query_row(
                "SELECT prepared_command_id, workspace_id,
                        relative_path_version, relative_target, move_destination, operation, expected_base_kind,
                        platform_identity_version, expected_platform_identity, expected_digest,
                        expected_size_bytes, proposed_digest, proposed_permissions, backup_digest, turn_id, attempt_id,
                        tool_call_id, intent_digest, effect_id
                 FROM managed_mutations WHERE session_id = ?1 AND mutation_id = ?2",
                params![session_id.as_str(), record.mutation_id().as_str()],
                |row| {
                    Ok(StoredMutationRow {
                        prepared_command_id: row.get(0)?,
                        workspace_id: row.get(1)?,
                        relative_path_version: row.get(2)?,
                        relative_target: row.get(3)?,
                        move_destination: row.get(4)?,
                        operation: row.get(5)?,
                        expected_base_kind: row.get(6)?,
                        platform_identity_version: row.get(7)?,
                        expected_platform_identity: row.get(8)?,
                        expected_digest: row.get(9)?,
                        expected_size_bytes: row.get(10)?,
                        proposed_digest: row.get(11)?,
                        proposed_permissions: row.get(12)?,
                        backup_digest: row.get(13)?,
                        turn_id: row.get(14)?,
                        attempt_id: row.get(15)?,
                        tool_call_id: row.get(16)?,
                        intent_digest: row.get(17)?,
                        effect_id: row.get(18)?,
                    })
                },
            )
            .optional()
            .map_err(map_sqlite)?
            .ok_or_else(|| corrupt("replayed mutation lacks its authoritative entity row"))?;
        let (base_kind, identity_version, identity, expected_digest, expected_size) =
            match record.expected_base() {
                ExpectedWorkspaceBaseV1::Absent => ("absent", None, None, None, None),
                ExpectedWorkspaceBaseV1::Existing { identity, content } => (
                    "existing",
                    Some(i64::from(codepursuit_core::PLATFORM_IDENTITY_VERSION_V1)),
                    Some(identity.as_bytes().to_vec()),
                    Some(content.digest().to_lower_hex()),
                    Some(to_sqlite_u64(content.size_bytes(), "expected base size")?),
                ),
            };
        if stored.workspace_id != record.workspace_id().as_str()
            || stored.relative_path_version
                != i64::from(codepursuit_core::WORKSPACE_RELATIVE_PATH_VERSION_V1)
            || stored.relative_target != record.relative_target().as_str()
            || stored.move_destination
                != record
                    .move_destination()
                    .map(|destination| destination.as_str().to_owned())
            || stored.operation != record.operation().as_str()
            || stored.expected_base_kind != base_kind
            || stored.platform_identity_version != identity_version
            || stored.expected_platform_identity != identity
            || stored.expected_digest != expected_digest
            || stored.expected_size_bytes != expected_size
            || stored.proposed_digest
                != record.proposed().map(|value| value.digest().to_lower_hex())
            || stored.proposed_permissions != record.proposed_permissions().map(i64::from)
            || stored.backup_digest != record.backup().map(|value| value.digest().to_lower_hex())
            || stored.turn_id != record.tool_intent().turn_id().as_str()
            || stored.attempt_id != record.tool_intent().attempt_id().as_str()
            || stored.tool_call_id != record.tool_intent().tool_call_id().as_str()
            || stored.intent_digest != record.tool_intent().intent_digest().as_str()
            || stored.effect_id != record.tool_intent().effect_id().as_str()
        {
            return Err(corrupt(format!(
                "managed mutation {} entity fields do not match replay",
                record.mutation_id().as_str()
            )));
        }

        let phase = projection
            .managed_mutation_phase(record.mutation_id())
            .ok_or_else(|| corrupt("replayed mutation has no lifecycle phase"))?;
        let expected_events = [
            (
                1_i64,
                "prepared",
                codepursuit_core::ReducerEvent::WorkspaceMutationPrepared {
                    record: Box::new(record.clone()),
                },
            ),
            (
                2,
                "applied",
                codepursuit_core::ReducerEvent::WorkspaceMutationApplied {
                    mutation_id: record.mutation_id().clone(),
                },
            ),
            (
                3,
                "finalized",
                codepursuit_core::ReducerEvent::WorkspaceMutationFinalized {
                    mutation_id: record.mutation_id().clone(),
                },
            ),
        ];
        let expected_len = match phase {
            codepursuit_core::ManagedMutationPhase::Prepared => 1,
            codepursuit_core::ManagedMutationPhase::Applied => 2,
            codepursuit_core::ManagedMutationPhase::Finalized => 3,
        };
        let mut expected_phases = Vec::with_capacity(expected_len);
        for (ordinal, phase_name, expected_event) in expected_events.into_iter().take(expected_len)
        {
            let (command_id, event_id) = records
                .iter()
                .find_map(|transaction| {
                    transaction.events().iter().find_map(|event| {
                        (event.event() == &expected_event).then(|| {
                            (
                                transaction.command_id().as_str().to_owned(),
                                event.event_id().as_str().to_owned(),
                            )
                        })
                    })
                })
                .ok_or_else(|| {
                    corrupt(format!("managed mutation {phase_name} event is missing"))
                })?;
            expected_phases.push((ordinal, phase_name.to_owned(), command_id, event_id));
        }
        if expected_phases[0].2 != stored.prepared_command_id {
            return Err(corrupt(
                "managed mutation prepare command does not match entity",
            ));
        }
        let stored_phases = connection
            .prepare(
                "SELECT ordinal, phase, command_id, event_id
                 FROM managed_mutation_phases
                 WHERE session_id = ?1 AND mutation_id = ?2 ORDER BY ordinal",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(
                        params![session_id.as_str(), record.mutation_id().as_str()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )?
                    .collect::<Result<Vec<(i64, String, String, String)>, _>>()
            })
            .map_err(map_sqlite)?;
        if stored_phases != expected_phases {
            return Err(corrupt(format!(
                "managed mutation {} phase does not match its Runtime fact",
                record.mutation_id().as_str()
            )));
        }

        let mut expected_refs = mutation_references(record)
            .map(|(role, reference)| {
                (
                    role.as_str().to_owned(),
                    "sha256".to_owned(),
                    reference.digest().to_lower_hex(),
                    to_sqlite_u64(reference.size_bytes(), "CAS reference size"),
                    reference.media_type().to_owned(),
                    reference.sensitivity().as_str().to_owned(),
                )
            })
            .map(|(role, algorithm, digest, size, media_type, sensitivity)| {
                Ok((role, algorithm, digest, size?, media_type, sensitivity))
            })
            .collect::<Result<Vec<_>, SqliteJournalError>>()?;
        expected_refs.sort();
        let mut statement = connection
            .prepare(
                "SELECT role, digest_algorithm, digest, size_bytes, media_type, sensitivity
                 FROM mutation_blob_refs
                 WHERE session_id = ?1 AND mutation_id = ?2 ORDER BY role",
            )
            .map_err(map_sqlite)?;
        let stored_refs = statement
            .query_map(
                params![session_id.as_str(), record.mutation_id().as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                },
            )
            .map_err(map_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        if stored_refs != expected_refs {
            return Err(corrupt(format!(
                "managed mutation {} CAS references do not match replay",
                record.mutation_id().as_str()
            )));
        }
        for (_, reference) in mutation_references(record) {
            let stored_size: i64 = connection
                .query_row(
                    "SELECT size_bytes FROM cas_blobs
                     WHERE digest_algorithm = 'sha256' AND digest = ?1",
                    [reference.digest().to_lower_hex()],
                    |row| row.get(0),
                )
                .map_err(map_sqlite)?;
            if stored_size != to_sqlite_u64(reference.size_bytes(), "CAS blob size")? {
                return Err(corrupt(format!(
                    "CAS blob {} metadata does not match its reference",
                    reference.digest().to_lower_hex()
                )));
            }
        }
    }
    Ok(())
}

fn load_events(
    statement: &mut rusqlite::Statement<'_>,
    session_id: &SessionId,
    command_id: &CommandId,
    proposals: &mut ProposalMap,
    mut digest: Option<&mut Sha256>,
) -> Result<Vec<ExecutionEventRecord>, SqliteJournalError> {
    let rows = statement
        .query_map(params![session_id.as_str(), command_id.as_str()], |row| {
            if let Some(digest) = digest.as_deref_mut() {
                resume::hash_row(digest, row)?;
            }
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<i64>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, String>(9)?,
            ))
        })
        .map_err(map_sqlite)?;
    // Most commands retain a single large event for the lifetime of the session.
    let mut events = Vec::with_capacity(1);
    for row in rows {
        let (
            sequence,
            event_id,
            turn_id,
            milliseconds,
            source,
            public_major,
            public_minor,
            digest_version,
            public_event_json,
            payload,
        ) = row.map_err(map_sqlite)?;
        let event = decode_event(&payload).map_err(|error| SqliteJournalError::Codec {
            detail: error.to_string(),
        })?;
        match &event {
            codepursuit_core::ReducerEvent::ToolProposalRecorded {
                attempt_id,
                proposal,
            } => {
                proposals.insert(
                    (attempt_id.clone(), proposal.tool_call_id().clone()),
                    proposal.clone(),
                );
            }
            codepursuit_core::ReducerEvent::HookIntentRecorded {
                attempt_id, intent, ..
            } => {
                let proposal =
                    hook_intent_proposal(intent).map_err(|error| SqliteJournalError::Codec {
                        detail: error.to_string(),
                    })?;
                proposals.insert(
                    (attempt_id.clone(), proposal.tool_call_id().clone()),
                    proposal,
                );
            }
            _ => {}
        }
        let record = ExecutionEventRecord::new(
            EventId::new(event_id).map_err(|error| corrupt(error.to_string()))?,
            session_id.clone(),
            TurnId::new(turn_id).map_err(|error| corrupt(error.to_string()))?,
            EventSequence(from_sqlite_u64(sequence, "event sequence")?),
            EventTimestamp {
                unix_milliseconds: milliseconds,
                source: TimestampSource::new(source).map_err(|error| corrupt(error.to_string()))?,
            },
            event,
        );
        validate_public_event_metadata(
            &record,
            public_major,
            public_minor,
            digest_version,
            public_event_json,
        )?;
        events.push(record);
    }
    Ok(events)
}

fn validate_public_event_metadata(
    record: &ExecutionEventRecord,
    stored_major: Option<i64>,
    stored_minor: Option<i64>,
    stored_digest_version: Option<i64>,
    stored_event_json: Option<String>,
) -> Result<(), SqliteJournalError> {
    let stored = match (
        stored_major,
        stored_minor,
        stored_digest_version,
        stored_event_json,
    ) {
        (None, None, None, None) => None,
        (Some(major), Some(minor), Some(digest), Some(event_json)) => Some((
            u16_from_sqlite(major, "public_schema_major")?,
            u16_from_sqlite(minor, "public_schema_minor")?,
            u16_from_sqlite(digest, "canonical_digest_input_version")?,
            event_json,
        )),
        _ => {
            return Err(corrupt(
                "public Durable Event version metadata is only partially populated",
            ));
        }
    };
    match (stored, record.durable_event_envelope()) {
        (None, None) => Ok(()),
        (Some((major, minor, digest, event_json)), Some(envelope)) => {
            let observed = SchemaVersion { major, minor };
            if observed != DURABLE_EVENT_SCHEMA_VERSION {
                return Err(SqliteJournalError::UnsupportedPublicDurableEventSchema {
                    observed,
                    supported: DURABLE_EVENT_SCHEMA_VERSION,
                });
            }
            let persisted_event: DurableEvent =
                serde_json::from_str(&event_json).map_err(|error| SqliteJournalError::Codec {
                    detail: format!("persisted public Durable Event is invalid: {error}"),
                })?;
            let supported_digest = CANONICAL_DIGEST_INPUT_VERSION_V1.0;
            if digest != supported_digest {
                return Err(SqliteJournalError::UnsupportedCanonicalDigestInputVersion {
                    observed: digest,
                    supported: supported_digest,
                });
            }
            if envelope.schema_version != observed
                || envelope.canonical_digest_input_version.0 != digest
                || envelope.event != persisted_event
            {
                return Err(corrupt(
                    "stored public Durable Event does not match its recovery-private fact",
                ));
            }
            Ok(())
        }
        (None, Some(_)) => Err(corrupt(
            "public Durable Event lacks persisted schema and digest metadata",
        )),
        (Some(_), None) => Err(corrupt(
            "private recovery event carries public Durable Event metadata",
        )),
    }
}

fn load_ledger(
    statement: &mut rusqlite::Statement<'_>,
    session_id: &SessionId,
    command_id: &CommandId,
    proposals: &ProposalMap,
    expected_count: i64,
    mut digest: Option<&mut Sha256>,
) -> Result<Vec<SemanticLedgerEntry>, SqliteJournalError> {
    let rows = statement
        .query_map(params![session_id.as_str(), command_id.as_str()], |row| {
            if let Some(digest) = digest.as_deref_mut() {
                resume::hash_row(digest, row)?;
            }
            row.get::<_, String>(0)
        })
        .map_err(map_sqlite)?;
    // Counts are unverified. Reserve at most one entry and read even if zero is declared.
    let mut ledger = Vec::with_capacity(usize::from(expected_count > 0));
    for row in rows {
        let payload = row.map_err(map_sqlite)?;
        ledger.push(decode_ledger(&payload, proposals).map_err(|error| {
            SqliteJournalError::Codec {
                detail: error.to_string(),
            }
        })?);
    }
    Ok(ledger)
}

fn notify_mutation(
    observer: &mut Option<&mut dyn FnMut(MutationPrepareStage)>,
    stage: MutationPrepareStage,
) {
    if let Some(observer) = observer {
        observer(stage);
    }
}

fn open_bound_cas_store(
    connection: &Connection,
    root: &Path,
) -> Result<CasStore, SqliteJournalError> {
    let database_id = database_storage_identity(connection)?;
    let binding = connection
        .query_row(
            "SELECT store_id, layout_version, digest_algorithm
             FROM cas_store_binding WHERE singleton = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u16>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(map_sqlite)?
        .ok_or(SqliteJournalError::CasStoreIdentityMismatch)?;
    if binding.1 != crate::CAS_LAYOUT_VERSION_V1 || binding.2 != crate::CAS_DIGEST_ALGORITHM_V1 {
        return Err(SqliteJournalError::CasStoreIdentityMismatch);
    }
    CasStore::create_or_open(root, &database_id, Some(&binding.0)).map_err(Into::into)
}

fn mutation_references(
    record: &ManagedMutationRecordV1,
) -> impl Iterator<Item = (BlobRole, &CasBlobReferenceV1)> {
    record
        .proposed()
        .map(|reference| (BlobRole::Proposed, reference))
        .into_iter()
        .chain(
            record
                .backup()
                .map(|reference| (BlobRole::Backup, reference)),
        )
}

fn command_exists(
    connection: &Connection,
    session_id: &SessionId,
    command_id: &CommandId,
) -> Result<bool, SqliteJournalError> {
    Ok(connection
        .query_row(
            "SELECT 1 FROM runtime_commands WHERE session_id = ?1 AND command_id = ?2",
            params![session_id.as_str(), command_id.as_str()],
            |_| Ok(()),
        )
        .optional()
        .map_err(map_sqlite)?
        .is_some())
}

fn require_current_projection(
    projection: &SessionState,
    expected_revision: Revision,
    durable_revision: Revision,
) -> Result<(), SqliteJournalError> {
    if durable_revision != expected_revision {
        return Err(SqliteJournalError::RevisionConflict {
            expected: expected_revision,
            current: durable_revision,
        });
    }
    if projection.revision() != expected_revision {
        return Err(SqliteJournalError::RevisionConflict {
            expected: expected_revision,
            current: projection.revision(),
        });
    }
    Ok(())
}

fn exact_prepare_outcome(
    connection: &Connection,
    authoritative: &LoadedDatabaseState,
    command_id: &CommandId,
    expected_revision: Revision,
    request: &PrepareMutationRequest,
    store: &CasStore,
) -> Result<PrepareMutationOutcome, SqliteJournalError> {
    let record = request.record();
    let projected = authoritative
        .projection
        .managed_mutations()
        .iter()
        .find(|existing| existing.mutation_id() == record.mutation_id());
    let entity = connection
        .query_row(
            "SELECT prepared_command_id, effect_id
             FROM managed_mutations WHERE session_id = ?1 AND mutation_id = ?2",
            params![
                record.tool_intent().session_id().as_str(),
                record.mutation_id().as_str()
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(map_sqlite)?;
    let transaction = authoritative
        .records
        .iter()
        .find(|transaction| transaction.command_id() == command_id)
        .ok_or_else(|| corrupt("command identity has no recoverable transaction"))?;
    if transaction.base_revision() != expected_revision
        || transaction.events().len() != 1
        || !transaction.ledger().is_empty()
        || transaction.events()[0].event()
            != &(codepursuit_core::ReducerEvent::WorkspaceMutationPrepared {
                record: Box::new(record.clone()),
            })
    {
        return Err(SqliteJournalError::CommandIdConflict {
            command_id: command_id.clone(),
        });
    }
    let (Some(projected), Some((prepared_command, effect_id))) = (projected, entity) else {
        return Err(SqliteJournalError::MutationStateCorrupt {
            detail: format!(
                "mutation {}, command {}, projection, and entity facts are not atomic",
                record.mutation_id().as_str(),
                command_id.as_str()
            ),
        });
    };
    if projected != record
        || prepared_command != command_id.as_str()
        || effect_id != record.tool_intent().effect_id().as_str()
    {
        return Err(SqliteJournalError::MutationStateCorrupt {
            detail: format!(
                "mutation {}, command {}, projection, and entity facts are not atomic",
                record.mutation_id().as_str(),
                command_id.as_str()
            ),
        });
    }
    for (_, reference) in mutation_references(record) {
        store.verify_reference(reference).map_err(|error| {
            SqliteJournalError::MutationStateCorrupt {
                detail: format!(
                    "committed CAS reference {} is unavailable or corrupt: {error}",
                    reference.digest().to_lower_hex()
                ),
            }
        })?;
    }
    store.revalidate_namespace()?;
    Ok(PrepareMutationOutcome::AlreadyPrepared(record.clone()))
}

fn prepare_reduction(
    connection: &Connection,
    projection: &SessionState,
    expected_revision: Revision,
    request: &PrepareMutationRequest,
) -> Result<Reduction, SqliteJournalError> {
    let record = request.record();
    let projected = projection
        .managed_mutations()
        .iter()
        .find(|existing| existing.mutation_id() == record.mutation_id());
    let entity_exists = connection
        .query_row(
            "SELECT 1 FROM managed_mutations WHERE session_id = ?1 AND mutation_id = ?2",
            params![
                record.tool_intent().session_id().as_str(),
                record.mutation_id().as_str()
            ],
            |_| Ok(()),
        )
        .optional()
        .map_err(map_sqlite)?
        .is_some();
    match (projected, entity_exists) {
        (Some(existing), _) if existing != record => {
            return Err(SqliteJournalError::MutationIdConflict {
                mutation_id: record.mutation_id().clone(),
            });
        }
        (Some(_), true) => {
            return Err(SqliteJournalError::MutationIdConflict {
                mutation_id: record.mutation_id().clone(),
            });
        }
        (None, true) | (Some(_), false) => {
            return Err(SqliteJournalError::MutationStateCorrupt {
                detail: format!(
                    "mutation {} projection and entity facts are not atomic",
                    record.mutation_id().as_str()
                ),
            });
        }
        (None, false) => {}
    }
    let effect_owner = connection
        .query_row(
            "SELECT mutation_id FROM managed_mutations
             WHERE session_id = ?1 AND effect_id = ?2",
            params![
                record.tool_intent().session_id().as_str(),
                record.tool_intent().effect_id().as_str()
            ],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    if effect_owner.is_some() {
        return Err(SqliteJournalError::MutationEffectConflict {
            effect_id: record.tool_intent().effect_id().clone(),
        });
    }
    reduce(
        projection,
        ReducerCommand {
            expected_revision,
            action: ReducerAction::PrepareWorkspaceMutation {
                record: Box::new(record.clone()),
            },
        },
    )
    .map_err(|error| SqliteJournalError::MutationPrecondition {
        detail: error.to_string(),
    })
}

fn insert_cas_blob(
    connection: &Connection,
    reference: &CasBlobReferenceV1,
) -> Result<(), SqliteJournalError> {
    connection
        .execute(
            "INSERT INTO cas_blobs(
                 digest_algorithm, digest, size_bytes
             ) VALUES ('sha256', ?1, ?2)
             ON CONFLICT(digest_algorithm, digest) DO NOTHING",
            params![
                reference.digest().to_lower_hex(),
                to_sqlite_u64(reference.size_bytes(), "CAS blob size")?,
            ],
        )
        .map_err(map_sqlite)?;
    let stored_size: i64 = connection
        .query_row(
            "SELECT size_bytes FROM cas_blobs
             WHERE digest_algorithm = 'sha256' AND digest = ?1",
            [reference.digest().to_lower_hex()],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    if from_sqlite_u64(stored_size, "CAS blob size")? != reference.size_bytes() {
        return Err(SqliteJournalError::MutationStateCorrupt {
            detail: format!(
                "CAS metadata for {} conflicts with the prepared reference",
                reference.digest().to_lower_hex()
            ),
        });
    }
    Ok(())
}

fn insert_managed_mutation(
    connection: &Connection,
    session_id: &SessionId,
    command_id: &CommandId,
    record: &ManagedMutationRecordV1,
) -> Result<(), SqliteJournalError> {
    let (base_kind, identity_version, identity, expected_digest, expected_size) =
        match record.expected_base() {
            ExpectedWorkspaceBaseV1::Absent => ("absent", None, None, None, None),
            ExpectedWorkspaceBaseV1::Existing { identity, content } => (
                "existing",
                Some(i64::from(codepursuit_core::PLATFORM_IDENTITY_VERSION_V1)),
                Some(identity.as_bytes()),
                Some(content.digest().to_lower_hex()),
                Some(to_sqlite_u64(content.size_bytes(), "expected base size")?),
            ),
        };
    connection
        .execute(
            "INSERT INTO managed_mutations(
                 session_id, mutation_id, prepared_command_id,
                 workspace_id, relative_path_version, relative_target, move_destination, operation,
                 expected_base_kind, platform_identity_version, expected_platform_identity,
                 expected_digest, expected_size_bytes, proposed_digest, proposed_permissions,
                 backup_digest,
                 turn_id, attempt_id, tool_call_id, intent_digest, effect_id
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                 ?15, ?16, ?17, ?18, ?19, ?20, ?21
             )",
            params![
                session_id.as_str(),
                record.mutation_id().as_str(),
                command_id.as_str(),
                record.workspace_id().as_str(),
                i64::from(codepursuit_core::WORKSPACE_RELATIVE_PATH_VERSION_V1),
                record.relative_target().as_str(),
                record
                    .move_destination()
                    .map(|destination| destination.as_str()),
                record.operation().as_str(),
                base_kind,
                identity_version,
                identity,
                expected_digest,
                expected_size,
                record.proposed().map(|value| value.digest().to_lower_hex()),
                record.proposed_permissions().map(i64::from),
                record.backup().map(|value| value.digest().to_lower_hex()),
                record.tool_intent().turn_id().as_str(),
                record.tool_intent().attempt_id().as_str(),
                record.tool_intent().tool_call_id().as_str(),
                record.tool_intent().intent_digest().as_str(),
                record.tool_intent().effect_id().as_str(),
            ],
        )
        .map_err(map_sqlite)?;
    Ok(())
}

fn insert_mutation_reference(
    connection: &Connection,
    session_id: &SessionId,
    mutation_id: &WorkspaceMutationId,
    role: BlobRole,
    reference: &CasBlobReferenceV1,
) -> Result<(), SqliteJournalError> {
    connection
        .execute(
            "INSERT INTO mutation_blob_refs(
                 session_id, mutation_id, role, digest_algorithm, digest,
                 size_bytes, media_type, sensitivity
             ) VALUES (?1, ?2, ?3, 'sha256', ?4, ?5, ?6, ?7)",
            params![
                session_id.as_str(),
                mutation_id.as_str(),
                role.as_str(),
                reference.digest().to_lower_hex(),
                to_sqlite_u64(reference.size_bytes(), "CAS reference size")?,
                reference.media_type(),
                reference.sensitivity().as_str(),
            ],
        )
        .map_err(map_sqlite)?;
    Ok(())
}

fn insert_mutation_phase(
    connection: &Connection,
    session_id: &SessionId,
    mutation_id: &WorkspaceMutationId,
    command_id: &CommandId,
    event_id: &EventId,
) -> Result<(), SqliteJournalError> {
    connection
        .execute(
            "INSERT INTO managed_mutation_phases(
                 session_id, mutation_id, ordinal, phase, command_id, event_id
             ) VALUES (?1, ?2, 1, 'prepared', ?3, ?4)",
            params![
                session_id.as_str(),
                mutation_id.as_str(),
                command_id.as_str(),
                event_id.as_str(),
            ],
        )
        .map_err(map_sqlite)?;
    Ok(())
}

fn insert_mutation_phase_transition(
    connection: &Connection,
    session_id: &SessionId,
    mutation_id: &WorkspaceMutationId,
    command_id: &CommandId,
    event_id: &EventId,
    phase: codepursuit_core::ManagedMutationPhase,
) -> Result<(), SqliteJournalError> {
    let (ordinal, phase_name) = match phase {
        codepursuit_core::ManagedMutationPhase::Prepared => (1, "prepared"),
        codepursuit_core::ManagedMutationPhase::Applied => (2, "applied"),
        codepursuit_core::ManagedMutationPhase::Finalized => (3, "finalized"),
    };
    connection
        .execute(
            "INSERT INTO managed_mutation_phases(
                 session_id, mutation_id, ordinal, phase, command_id, event_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                session_id.as_str(),
                mutation_id.as_str(),
                ordinal,
                phase_name,
                command_id.as_str(),
                event_id.as_str(),
            ],
        )
        .map_err(map_sqlite)?;
    Ok(())
}

fn require_workspace_binding(
    connection: &Connection,
    session_id: &SessionId,
    workspace_id: &codepursuit_protocol::WorkspaceId,
) -> Result<(), SqliteJournalError> {
    let exists = connection
        .query_row(
            "SELECT 1 FROM workspace_root_bindings
             WHERE session_id = ?1 AND workspace_id = ?2",
            params![session_id.as_str(), workspace_id.as_str()],
            |_| Ok(()),
        )
        .optional()
        .map_err(map_sqlite)?
        .is_some();
    if exists {
        Ok(())
    } else {
        Err(SqliteJournalError::WorkspaceRootBindingRequired {
            workspace_id: workspace_id.clone(),
        })
    }
}

fn require_exact_workspace_binding(
    connection: &Connection,
    session_id: &SessionId,
    binding: &WorkspaceRootBindingV1,
) -> Result<(), SqliteJournalError> {
    let stored = connection
        .query_row(
            "SELECT identity_schema_version, root_identity
             FROM workspace_root_bindings
             WHERE session_id = ?1 AND workspace_id = ?2",
            params![session_id.as_str(), binding.workspace_id().as_str()],
            |row| Ok((row.get::<_, u16>(0)?, row.get::<_, Vec<u8>>(1)?)),
        )
        .optional()
        .map_err(map_sqlite)?;
    match stored {
        Some((version, identity))
            if version == codepursuit_core::PLATFORM_IDENTITY_VERSION_V1
                && identity == binding.root_identity().as_bytes() =>
        {
            Ok(())
        }
        Some(_) => Err(SqliteJournalError::WorkspaceRootBindingMismatch),
        None => Err(SqliteJournalError::WorkspaceRootBindingRequired {
            workspace_id: binding.workspace_id().clone(),
        }),
    }
}

fn build_transaction_from_projection(
    projection: &SessionState,
    last_sequence: EventSequence,
    command_id: &CommandId,
    expected_revision: Revision,
    reduction: &Reduction,
    ledger_delta: Vec<SemanticLedgerEntry>,
) -> Result<ExecutionTransaction, SqliteJournalError> {
    let mut sequence = last_sequence
        .0
        .checked_add(1)
        .ok_or(SqliteJournalError::SequenceExhausted)?;
    let mut current_turn = projection.current_turn().map(|turn| turn.id().clone());
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| SqliteJournalError::ClockBeforeUnixEpoch)?
        .as_millis();
    let timestamp =
        i64::try_from(timestamp).map_err(|_| SqliteJournalError::NumericOutOfRange {
            field: "timestamp milliseconds",
        })?;
    let source = TimestampSource::new("sqlite-runtime-journal")
        .expect("a static non-empty timestamp source is valid");
    let mut events = Vec::with_capacity(reduction.events().len());
    for event in reduction.events() {
        match event {
            codepursuit_core::ReducerEvent::TurnStarted { turn_id }
            | codepursuit_core::ReducerEvent::ReviewStarted {
                review: codepursuit_protocol::ReviewStartedPayload { turn_id, .. },
            }
            | codepursuit_core::ReducerEvent::ReviewOutcomeCommitted {
                review: codepursuit_protocol::ReviewOutcomeCommittedPayload { turn_id, .. },
            }
            | codepursuit_core::ReducerEvent::LocalShellStarted {
                shell: codepursuit_protocol::LocalShellStartedPayload { turn_id, .. },
            }
            | codepursuit_core::ReducerEvent::LocalShellOutcomeCommitted {
                shell: codepursuit_protocol::LocalShellOutcomeCommittedPayload { turn_id, .. },
            } => {
                current_turn = Some(turn_id.clone());
            }
            _ => {}
        }
        let turn_id = current_turn
            .clone()
            .ok_or(SqliteJournalError::EventWithoutTurn)?;
        let event_id = EventId::new(format!(
            "{}:event:{sequence}",
            projection.session_id().as_str()
        ))
        .expect("Session identity plus a sequence creates a non-empty event ID");
        events.push(ExecutionEventRecord::new(
            event_id,
            projection.session_id().clone(),
            turn_id,
            EventSequence(sequence),
            EventTimestamp {
                unix_milliseconds: timestamp,
                source: source.clone(),
            },
            event.clone(),
        ));
        sequence = sequence
            .checked_add(1)
            .ok_or(SqliteJournalError::SequenceExhausted)?;
    }
    Ok(ExecutionTransaction::new(
        command_id.clone(),
        expected_revision,
        reduction.state().revision(),
        events,
        ledger_delta,
    ))
}

fn encode_input_consumption(
    consumption: Option<&InputConsumption>,
) -> Result<Option<String>, SqliteJournalError> {
    consumption
        .map(|source| {
            let value = match source {
                InputConsumption::Queue { queue_id } => serde_json::json!({"queue_id": queue_id}),
                InputConsumption::Composer { version } => {
                    serde_json::json!({"composer_version": version})
                }
                InputConsumption::Recovery {
                    recovery_id,
                    version,
                } => serde_json::json!({"recovery_id": recovery_id, "version": version}),
                InputConsumption::Pending {
                    recovery_id,
                    version,
                } => {
                    serde_json::json!({"pending_recovery_id": recovery_id, "version": version})
                }
            };
            serde_json::to_string(&value).map_err(|error| SqliteJournalError::Codec {
                detail: error.to_string(),
            })
        })
        .transpose()
}

fn consume_input(
    connection: &Connection,
    session_id: &SessionId,
    consumption: Option<&InputConsumption>,
    consumer: Option<&InputAttempt>,
) -> Result<(), SqliteJournalError> {
    match consumption {
        None => {}
        Some(InputConsumption::Queue { queue_id }) => {
            let deleted = connection
                .execute(
                    "DELETE FROM follow_up_queue WHERE session_id = ?1 AND queue_id = ?2",
                    params![session_id.as_str(), queue_id],
                )
                .map_err(map_sqlite)?;
            if deleted != 1 {
                return Err(SqliteJournalError::FollowUpQueueStale {
                    queue_id: queue_id.clone(),
                });
            }
        }
        Some(InputConsumption::Composer { version }) => {
            consume_composer(connection, session_id, *version)?;
        }
        Some(InputConsumption::Recovery {
            recovery_id,
            version,
        }) => {
            let deleted = connection.execute(
                "DELETE FROM recovered_inputs WHERE session_id = ?1 AND recovery_id = ?2 AND version = ?3 AND submission_json IS NULL",
                params![session_id.as_str(), recovery_id, to_sqlite_u64(*version, "recovered input version")?],
            ).map_err(map_sqlite)?;
            if deleted != 1 {
                return Err(SqliteJournalError::InputVersionConflict {
                    detail: format!(
                        "recovered input {recovery_id} at version {version} is missing or has changed"
                    ),
                });
            }
            clear_recovery_edit(connection, session_id, recovery_id, *version)?;
        }
        Some(InputConsumption::Pending {
            recovery_id,
            version,
        }) => {
            let row = load_recovered_row(connection, session_id, recovery_id)?
                .filter(|row| row.canonical.version == *version)
                .ok_or_else(|| input_conflict("pending input is missing or has changed"))?;
            let submission = row
                .submission
                .ok_or_else(|| input_conflict("pending submission is missing"))?;
            if submission.state != RecoveredInputState::Pending
                || consumer != Some(&submission.attempt)
            {
                return Err(input_conflict(
                    "pending input belongs to another attempt or is not pending",
                ));
            }
            if let Some(InputConsumption::Composer { version }) = submission.source {
                consume_composer(connection, session_id, version)?;
            }
            connection.execute(
                "DELETE FROM recovered_inputs WHERE session_id = ?1 AND recovery_id = ?2 AND version = ?3",
                params![session_id.as_str(), recovery_id, to_sqlite_u64(*version, "recovered input version")?],
            ).map_err(map_sqlite)?;
            clear_recovery_edit(connection, session_id, recovery_id, *version)?;
        }
    }
    Ok(())
}

fn consume_composer(
    connection: &Connection,
    session_id: &SessionId,
    version: u64,
) -> Result<(), SqliteJournalError> {
    connection.execute(
        "INSERT INTO session_input_drafts(session_id, version, input, attachments_json) VALUES (?1, ?2, '', '[]')
         ON CONFLICT(session_id) DO UPDATE SET version = excluded.version, input = '', attachments_json = '[]'
         WHERE session_input_drafts.version <= excluded.version",
        params![session_id.as_str(), to_sqlite_u64(version, "input draft version")?],
    ).map_err(map_sqlite)?;
    Ok(())
}

fn insert_command(
    connection: &Connection,
    session_id: &SessionId,
    transaction: &ExecutionTransaction,
    consumption: Option<&InputConsumption>,
) -> Result<(), SqliteJournalError> {
    let started_queue_id = match consumption {
        Some(InputConsumption::Queue { queue_id }) => Some(queue_id.as_str()),
        _ => None,
    };
    let consumption_json = encode_input_consumption(consumption)?;
    connection
        .execute(
            "INSERT INTO runtime_commands(
                 session_id, command_id, base_revision, next_revision, event_count, ledger_count,
                 started_queue_id, input_consumption_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                session_id.as_str(),
                transaction.command_id().as_str(),
                to_sqlite_u64(transaction.base_revision().0, "base revision")?,
                to_sqlite_u64(transaction.next_revision().0, "next revision")?,
                to_sqlite_usize(transaction.events().len(), "event count")?,
                to_sqlite_usize(transaction.ledger().len(), "ledger count")?,
                started_queue_id,
                consumption_json,
            ],
        )
        .map_err(map_sqlite)?;
    Ok(())
}

fn insert_events(
    connection: &Connection,
    transaction: &ExecutionTransaction,
) -> Result<(), SqliteJournalError> {
    for (ordinal, event) in transaction.events().iter().enumerate() {
        let payload = encode_event(event.event()).map_err(|error| SqliteJournalError::Codec {
            detail: error.to_string(),
        })?;
        let public_envelope = event.durable_event_envelope();
        let public_schema_major = public_envelope
            .as_ref()
            .map(|envelope| i64::from(envelope.schema_version.major));
        let public_schema_minor = public_envelope
            .as_ref()
            .map(|envelope| i64::from(envelope.schema_version.minor));
        let canonical_digest_input_version = public_envelope
            .as_ref()
            .map(|envelope| i64::from(envelope.canonical_digest_input_version.0));
        let public_event_json = public_envelope
            .as_ref()
            .map(|envelope| serde_json::to_string(&envelope.event))
            .transpose()
            .map_err(|error| SqliteJournalError::Codec {
                detail: format!("public Durable Event encoding failed: {error}"),
            })?;
        connection
            .execute(
                "INSERT INTO execution_events(
                     session_id, sequence, event_id, command_id, ordinal, turn_id,
                     timestamp_milliseconds, timestamp_source, public_event_schema_major,
                     public_event_schema_minor,
                     public_digest_input_version, public_event_json, payload_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    event.session_id().as_str(),
                    to_sqlite_u64(event.sequence().0, "event sequence")?,
                    event.event_id().as_str(),
                    transaction.command_id().as_str(),
                    to_sqlite_usize(ordinal, "event ordinal")?,
                    event.turn_id().as_str(),
                    event.timestamp().unix_milliseconds,
                    event.timestamp().source.as_str(),
                    public_schema_major,
                    public_schema_minor,
                    canonical_digest_input_version,
                    public_event_json,
                    payload,
                ],
            )
            .map_err(map_sqlite)?;
    }
    Ok(())
}

fn insert_tool_image_references(
    connection: &Connection,
    transaction: &ExecutionTransaction,
) -> Result<(), SqliteJournalError> {
    let insert_result_images = |result: &ToolResult| -> Result<(), SqliteJournalError> {
        for reference in result.image_references() {
            let blob = tool_image_cas_reference(reference, result.sensitivity())?;
            insert_cas_blob(connection, &blob)?;
        }
        Ok(())
    };
    for event_record in transaction.events() {
        let codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
            result: Some(result),
            ..
        } = event_record.event()
        else {
            continue;
        };
        insert_result_images(result)?;
    }
    for entry in transaction.ledger() {
        if let SemanticLedgerEntry::CanonicalToolOutcomeCommitted { outcome, .. } = entry {
            match outcome {
                codepursuit_protocol::CanonicalToolOutcome::Effect(effect) => {
                    if let Some(result) = effect.result.as_ref() {
                        insert_result_images(result)?;
                    }
                }
                codepursuit_protocol::CanonicalToolOutcome::Effects(effects) => {
                    for disposition in effects.effects() {
                        if let codepursuit_protocol::EffectDisposition::Observed(effect) =
                            disposition
                            && let Some(result) = effect.result.as_ref()
                        {
                            insert_result_images(result)?;
                        }
                    }
                }
                codepursuit_protocol::CanonicalToolOutcome::NotExecuted(_) => {}
            }
        }
    }
    Ok(())
}

fn insert_tool_output_artifacts(
    connection: &Connection,
    session_id: &SessionId,
    transaction: &ExecutionTransaction,
) -> Result<(), SqliteJournalError> {
    for event_record in transaction.events() {
        let event = event_record.event();
        let codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
            attempt_id,
            effect_id,
            result: Some(result),
            ..
        } = event
        else {
            continue;
        };
        for reference in result.output_references() {
            let stored_bytes = reference.stored_bytes;
            if stored_bytes == 0
                || stored_bytes
                    > u64::try_from(MAX_TOOL_OUTPUT_ARTIFACT_BYTES).expect("cap fits u64")
                || reference.head_bytes > stored_bytes
            {
                return Err(SqliteJournalError::ToolOutputReferenceInvalid {
                    detail: "tool output reference exceeds its bounded metadata contract"
                        .to_owned(),
                });
            }
            let digest = Sha256Digest::from_lower_hex(&reference.digest).map_err(|_| {
                SqliteJournalError::ToolOutputReferenceInvalid {
                    detail: "tool output digest is not lowercase SHA-256".to_owned(),
                }
            })?;
            let blob = CasBlobReferenceV1::new(
                digest,
                stored_bytes,
                "text/plain",
                CasSensitivity::Workspace,
            )
            .map_err(|error| SqliteJournalError::ToolOutputReferenceInvalid {
                detail: error.to_string(),
            })?;
            insert_cas_blob(connection, &blob)?;
            connection
                .execute(
                    "INSERT INTO tool_output_artifacts(
                         session_id, attempt_id, effect_id, stream, digest_algorithm, digest,
                         size_bytes, head_bytes, unavailable_bytes, media_type,
                         sensitivity, recorded_event_sequence
                     ) VALUES (?1, ?2, ?3, ?4, 'sha256', ?5, ?6, ?7, ?8, 'text/plain', ?9, ?10)",
                    params![
                        session_id.as_str(),
                        attempt_id.as_str(),
                        effect_id.as_str(),
                        reference.stream.as_str(),
                        blob.digest().to_lower_hex(),
                        to_sqlite_u64(blob.size_bytes(), "tool output size")?,
                        to_sqlite_u64(reference.head_bytes, "tool output head size")?,
                        to_sqlite_u64(reference.unavailable_bytes, "tool output unavailable size")?,
                        tool_result_sensitivity_as_str(result.sensitivity()),
                        to_sqlite_u64(event_record.sequence().0, "tool output event sequence")?,
                    ],
                )
                .map_err(map_sqlite)?;
        }
    }
    Ok(())
}

fn tool_result_sensitivity_as_str(sensitivity: ToolResultSensitivity) -> &'static str {
    match sensitivity {
        ToolResultSensitivity::Public => "public",
        ToolResultSensitivity::Workspace => "workspace",
        ToolResultSensitivity::Sensitive => "sensitive",
    }
}

fn insert_ledger(
    connection: &Connection,
    session_id: &SessionId,
    transaction: &ExecutionTransaction,
) -> Result<(), SqliteJournalError> {
    for (ordinal, entry) in transaction.ledger().iter().enumerate() {
        let payload = encode_ledger(entry).map_err(|error| SqliteJournalError::Codec {
            detail: error.to_string(),
        })?;
        connection
            .execute(
                "INSERT INTO semantic_ledger(
                     session_id, command_id, ordinal, payload_json
                 ) VALUES (?1, ?2, ?3, ?4)",
                params![
                    session_id.as_str(),
                    transaction.command_id().as_str(),
                    to_sqlite_usize(ordinal, "ledger ordinal")?,
                    payload,
                ],
            )
            .map_err(map_sqlite)?;
    }
    Ok(())
}

fn update_projection_cursor(
    connection: &Connection,
    session_id: &SessionId,
    expected: Revision,
    next: Revision,
    last_sequence: EventSequence,
) -> Result<(), SqliteJournalError> {
    let changed = connection
        .execute(
            "UPDATE runtime_projection
             SET revision = ?1, last_event_sequence = ?2
             WHERE session_id = ?3 AND revision = ?4",
            params![
                to_sqlite_u64(next.0, "projection revision")?,
                to_sqlite_u64(last_sequence.0, "projection sequence")?,
                session_id.as_str(),
                to_sqlite_u64(expected.0, "expected projection revision")?,
            ],
        )
        .map_err(map_sqlite)?;
    if changed != 1 {
        let current: i64 = connection
            .query_row(
                "SELECT revision FROM runtime_projection WHERE session_id = ?1",
                [session_id.as_str()],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
        return Err(SqliteJournalError::RevisionConflict {
            expected,
            current: Revision(from_sqlite_u64(current, "projection revision")?),
        });
    }
    Ok(())
}

fn matches_existing(
    existing: &ExecutionTransaction,
    expected_revision: Revision,
    reduction: &Reduction,
    ledger_delta: &[SemanticLedgerEntry],
) -> bool {
    existing.base_revision() == expected_revision
        && existing.next_revision() == reduction.state().revision()
        && existing.ledger() == ledger_delta
        && existing.events().len() == reduction.events().len()
        && existing
            .events()
            .iter()
            .map(ExecutionEventRecord::event)
            .eq(reduction.events().iter())
}

fn notify(observer: &mut Option<CommitObserver>, stage: SqliteCommitStage) {
    if let Some(observer) = observer {
        observer(stage);
    }
}

fn to_sqlite_u64(value: u64, field: &'static str) -> Result<i64, SqliteJournalError> {
    i64::try_from(value).map_err(|_| SqliteJournalError::NumericOutOfRange { field })
}

fn to_sqlite_usize(value: usize, field: &'static str) -> Result<i64, SqliteJournalError> {
    i64::try_from(value).map_err(|_| SqliteJournalError::NumericOutOfRange { field })
}

fn from_sqlite_u64(value: i64, field: &'static str) -> Result<u64, SqliteJournalError> {
    u64::try_from(value).map_err(|_| corrupt(format!("negative {field}")))
}

fn u16_from_sqlite(value: i64, field: &'static str) -> Result<u16, SqliteJournalError> {
    u16::try_from(value).map_err(|_| corrupt(format!("invalid {field}")))
}

fn usize_from_sqlite(value: i64, field: &'static str) -> Result<usize, SqliteJournalError> {
    usize::try_from(value).map_err(|_| corrupt(format!("invalid {field}")))
}

fn corrupt(detail: impl Into<String>) -> SqliteJournalError {
    SqliteJournalError::CorruptDatabase {
        detail: detail.into(),
    }
}

fn map_sqlite(error: rusqlite::Error) -> SqliteJournalError {
    match &error {
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) =>
        {
            SqliteJournalError::Busy {
                detail: error.to_string(),
            }
        }
        _ => SqliteJournalError::Sqlite {
            detail: error.to_string(),
        },
    }
}
