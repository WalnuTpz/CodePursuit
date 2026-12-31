use super::*;
use codepursuit_protocol::{EffectOutcome, McpResultMetadata, McpResultReference};
use std::sync::Mutex;

pub const MIN_MCP_RESULT_READ_BYTES: u32 = 4;
pub const MAX_MCP_RESULT_READ_BYTES: u32 = 48 * 1024;

/// One UTF-8 window of a retained, complete MCP observation.
#[derive(Clone, PartialEq, Eq)]
pub struct McpResultPage {
    pub reference: McpResultReference,
    pub sensitivity: ToolResultSensitivity,
    pub text: String,
    pub offset: u64,
    pub next_offset: Option<u64>,
}

impl fmt::Debug for McpResultPage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpResultPage")
            .field("digest", &self.reference.digest)
            .field("size_bytes", &self.reference.size_bytes)
            .field("sensitivity", &self.sensitivity)
            .field("offset", &self.offset)
            .field("next_offset", &self.next_offset)
            .field("text", &"<redacted>")
            .finish()
    }
}

#[derive(Default)]
pub(super) struct McpResultCache {
    entry: Mutex<Option<CachedMcpResult>>,
}

struct CachedMcpResult {
    digest: String,
    size_bytes: u64,
    text: Arc<str>,
}

impl ToolOutputStore {
    /// Publish text to CAS; the effect's terminal event establishes ownership.
    pub fn publish_mcp_result(
        &self,
        text: &str,
        source: McpResultMetadata,
        sensitivity: ToolResultSensitivity,
    ) -> Result<McpResultReference, SqliteJournalError> {
        let input = MutationBlobInput::new(
            text.as_bytes().to_vec(),
            "text/plain",
            cas_sensitivity(sensitivity),
        )
        .map_err(|error| SqliteJournalError::McpResultReferenceInvalid {
            detail: error.to_string(),
        })?;
        let store =
            CasStore::create_or_open(&self.root_path, &self.database_id, Some(&self.store_id))?;
        let blob = store.publish(BlobRole::Attachment, &input, &mut |_| {})?;
        store.revalidate_namespace()?;
        Ok(McpResultReference {
            digest: blob.digest().to_lower_hex(),
            size_bytes: blob.size_bytes(),
            source,
        })
    }

    /// Read a page owned by this Session or an inherited checkpoint prefix.
    pub fn read_mcp_result(
        &self,
        attempt_id: &ModelAttemptId,
        effect_id: &EffectId,
        offset: u64,
        max_bytes: u32,
    ) -> Result<McpResultPage, SqliteJournalError> {
        if !(MIN_MCP_RESULT_READ_BYTES..=MAX_MCP_RESULT_READ_BYTES).contains(&max_bytes) {
            return Err(SqliteJournalError::McpResultPageSizeInvalid {
                requested: max_bytes,
            });
        }
        let connection =
            Connection::open_with_flags(&self.database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(map_sqlite)?;
        configure_busy_timeout(&connection)?;
        let mut found = query_mcp_result(
            &connection,
            &self.session_id,
            attempt_id,
            effect_id,
            None,
            &self.session_id,
        )?;
        for (session_id, event_sequence) in &self.ancestor_event_sequences {
            if found.is_some() {
                break;
            }
            found = query_mcp_result(
                &connection,
                session_id,
                attempt_id,
                effect_id,
                Some(event_sequence.0),
                &self.session_id,
            )?;
        }
        let (reference, sensitivity) =
            found.ok_or_else(|| SqliteJournalError::McpResultNotFound {
                attempt_id: attempt_id.clone(),
                effect_id: effect_id.clone(),
            })?;
        let blob = mcp_result_cas_reference(&reference, sensitivity)?;
        if offset > reference.size_bytes {
            return Err(SqliteJournalError::McpResultRangeOutOfBounds {
                offset,
                size_bytes: reference.size_bytes,
            });
        }

        // The ownership lookup above must occur even when the bytes are cached.
        let cached = {
            let cache = self
                .mcp_result_cache
                .entry
                .lock()
                .expect("MCP result cache lock is not poisoned");
            cache
                .as_ref()
                .filter(|entry| {
                    entry.digest == reference.digest && entry.size_bytes == reference.size_bytes
                })
                .map(|entry| Arc::clone(&entry.text))
        };
        let text = match cached {
            Some(text) => text,
            None => {
                let store = CasStore::create_or_open(
                    &self.root_path,
                    &self.database_id,
                    Some(&self.store_id),
                )?;
                let bytes = store.read_reference(&blob)?;
                store.revalidate_namespace()?;
                let text: Arc<str> = String::from_utf8(bytes)
                    .map_err(|error| SqliteJournalError::McpResultReferenceInvalid {
                        detail: format!("retained MCP result is not UTF-8: {error}"),
                    })?
                    .into();
                let mut cache = self
                    .mcp_result_cache
                    .entry
                    .lock()
                    .expect("MCP result cache lock is not poisoned");
                *cache = Some(CachedMcpResult {
                    digest: reference.digest.clone(),
                    size_bytes: reference.size_bytes,
                    text: Arc::clone(&text),
                });
                text
            }
        };

        let start = usize::try_from(offset).expect("bounded MCP result offsets fit usize");
        if !text.is_char_boundary(start) {
            return Err(SqliteJournalError::McpResultInvalidByteOffset { offset });
        }
        let mut end = start.saturating_add(max_bytes as usize).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(McpResultPage {
            reference,
            sensitivity,
            text: text[start..end].to_owned(),
            offset,
            next_offset: (end < text.len()).then_some(end as u64),
        })
    }
}

fn query_mcp_result(
    connection: &Connection,
    session_id: &SessionId,
    attempt_id: &ModelAttemptId,
    effect_id: &EffectId,
    max_event_sequence: Option<u64>,
    requesting_session_id: &SessionId,
) -> Result<Option<(McpResultReference, ToolResultSensitivity)>, SqliteJournalError> {
    let max_event_sequence = max_event_sequence
        .map(|value| to_sqlite_u64(value, "MCP result checkpoint event sequence"))
        .transpose()?;
    let row = connection
        .query_row(
            "SELECT digest_algorithm, digest, size_bytes, source_json, sensitivity
             FROM mcp_result_artifacts
             WHERE session_id = ?1 AND attempt_id = ?2 AND effect_id = ?3
               AND (?4 IS NULL OR recorded_event_sequence <= ?4)
               AND (?1 = ?5 OR EXISTS (
                   SELECT 1 FROM runtime_sessions WHERE session_id = ?5
               ))",
            params![
                session_id.as_str(),
                attempt_id.as_str(),
                effect_id.as_str(),
                max_event_sequence,
                requesting_session_id.as_str(),
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()
        .map_err(map_sqlite)?;
    row.map(|(algorithm, digest, size, source, sensitivity)| {
        if algorithm != crate::CAS_DIGEST_ALGORITHM_V1 {
            return Err(SqliteJournalError::McpResultReferenceInvalid {
                detail: "unsupported MCP result digest algorithm".to_owned(),
            });
        }
        let source = serde_json::from_str(&source).map_err(|error| {
            SqliteJournalError::McpResultReferenceInvalid {
                detail: format!("invalid MCP result metadata: {error}"),
            }
        })?;
        let sensitivity = match sensitivity.as_str() {
            "public" => ToolResultSensitivity::Public,
            "workspace" => ToolResultSensitivity::Workspace,
            "sensitive" => ToolResultSensitivity::Sensitive,
            _ => {
                return Err(SqliteJournalError::McpResultReferenceInvalid {
                    detail: "invalid MCP result sensitivity".to_owned(),
                });
            }
        };
        Ok((
            McpResultReference {
                digest,
                size_bytes: from_sqlite_u64(size, "MCP result size")?,
                source,
            },
            sensitivity,
        ))
    })
    .transpose()
}

fn cas_sensitivity(sensitivity: ToolResultSensitivity) -> CasSensitivity {
    match sensitivity {
        ToolResultSensitivity::Public | ToolResultSensitivity::Workspace => {
            CasSensitivity::Workspace
        }
        ToolResultSensitivity::Sensitive => CasSensitivity::Sensitive,
    }
}

pub(super) fn mcp_result_cas_reference(
    reference: &McpResultReference,
    sensitivity: ToolResultSensitivity,
) -> Result<CasBlobReferenceV1, SqliteJournalError> {
    let digest = Sha256Digest::from_lower_hex(&reference.digest).map_err(|_| {
        SqliteJournalError::McpResultReferenceInvalid {
            detail: "MCP result digest is not lowercase SHA-256".to_owned(),
        }
    })?;
    CasBlobReferenceV1::new(
        digest,
        reference.size_bytes,
        "text/plain",
        cas_sensitivity(sensitivity),
    )
    .map_err(|error| SqliteJournalError::McpResultReferenceInvalid {
        detail: error.to_string(),
    })
}

pub(super) fn insert_mcp_result_artifacts(
    connection: &Connection,
    session_id: &SessionId,
    transaction: &ExecutionTransaction,
) -> Result<(), SqliteJournalError> {
    for event_record in transaction.events() {
        let codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
            attempt_id,
            effect_id,
            outcome,
            result: Some(result),
            ..
        } = event_record.event()
        else {
            continue;
        };
        let Some(reference) = result.mcp_result() else {
            continue;
        };
        if !matches!(outcome, EffectOutcome::Applied | EffectOutcome::Failed) {
            return Err(SqliteJournalError::McpResultReferenceInvalid {
                detail: "an MCP result requires an applied or failed effect".to_owned(),
            });
        }
        let blob = mcp_result_cas_reference(reference, result.sensitivity())?;
        insert_cas_blob(connection, &blob)?;
        let source_json = serde_json::to_string(&reference.source).map_err(|error| {
            SqliteJournalError::Codec {
                detail: error.to_string(),
            }
        })?;
        connection
            .execute(
                "INSERT INTO mcp_result_artifacts(
                    session_id, attempt_id, effect_id, digest_algorithm, digest,
                    size_bytes, source_json, sensitivity, recorded_event_sequence
                ) VALUES (?1, ?2, ?3, 'sha256', ?4, ?5, ?6, ?7, ?8)",
                params![
                    session_id.as_str(),
                    attempt_id.as_str(),
                    effect_id.as_str(),
                    reference.digest,
                    to_sqlite_u64(reference.size_bytes, "MCP result size")?,
                    source_json,
                    tool_result_sensitivity_as_str(result.sensitivity()),
                    to_sqlite_u64(event_record.sequence().0, "MCP result event sequence")?,
                ],
            )
            .map_err(map_sqlite)?;
    }
    Ok(())
}
