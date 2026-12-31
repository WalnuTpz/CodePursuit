use super::*;
use codepursuit_protocol::{EffectOutcome, WebSourceMetadata, WebSourceReference};
use std::sync::Mutex;

pub const MIN_WEB_SOURCE_READ_BYTES: u32 = 4;
pub const MAX_WEB_SOURCE_READ_BYTES: u32 = 48 * 1024;

/// One UTF-8 window of the extracted text retained for an earlier web fetch.
#[derive(Clone, PartialEq, Eq)]
pub struct WebSourcePage {
    pub reference: WebSourceReference,
    pub text: String,
    pub offset: u64,
    pub next_offset: Option<u64>,
}

impl fmt::Debug for WebSourcePage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WebSourcePage")
            .field("digest", &self.reference.digest)
            .field("size_bytes", &self.reference.size_bytes)
            .field("offset", &self.offset)
            .field("next_offset", &self.next_offset)
            .field("text", &"<redacted>")
            .finish()
    }
}

#[derive(Default)]
pub(super) struct WebSourceCache {
    entry: Mutex<Option<CachedWebSource>>,
}

struct CachedWebSource {
    digest: String,
    size_bytes: u64,
    text: Arc<str>,
}

impl ToolOutputStore {
    /// Publish extracted UTF-8 text to the bound CAS. The source becomes owned
    /// by a Session only when its ToolEffectOutcomeRecorded transaction commits.
    pub fn publish_web_source(
        &self,
        text: &str,
        source: WebSourceMetadata,
    ) -> Result<WebSourceReference, SqliteJournalError> {
        let input = MutationBlobInput::new(
            text.as_bytes().to_vec(),
            "text/plain",
            CasSensitivity::Workspace,
        )
        .map_err(|error| SqliteJournalError::WebSourceReferenceInvalid {
            detail: error.to_string(),
        })?;
        let store =
            CasStore::create_or_open(&self.root_path, &self.database_id, Some(&self.store_id))?;
        let blob = store.publish(BlobRole::Attachment, &input, &mut |_| {})?;
        store.revalidate_namespace()?;
        Ok(WebSourceReference {
            digest: blob.digest().to_lower_hex(),
            size_bytes: blob.size_bytes(),
            source,
        })
    }

    /// Read a page from an indexed source in this Session or its inherited
    /// checkpoint prefix. An index lookup precedes even a warm cache hit.
    pub fn read_web_source(
        &self,
        attempt_id: &ModelAttemptId,
        effect_id: &EffectId,
        offset: u64,
        max_bytes: u32,
    ) -> Result<WebSourcePage, SqliteJournalError> {
        if !(MIN_WEB_SOURCE_READ_BYTES..=MAX_WEB_SOURCE_READ_BYTES).contains(&max_bytes) {
            return Err(SqliteJournalError::WebSourcePageSizeInvalid {
                requested: max_bytes,
            });
        }
        let connection =
            Connection::open_with_flags(&self.database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(map_sqlite)?;
        configure_busy_timeout(&connection)?;
        let mut reference = query_web_source(
            &connection,
            &self.session_id,
            attempt_id,
            effect_id,
            None,
            &self.session_id,
        )?;
        for (session_id, event_sequence) in &self.ancestor_event_sequences {
            if reference.is_some() {
                break;
            }
            reference = query_web_source(
                &connection,
                session_id,
                attempt_id,
                effect_id,
                Some(event_sequence.0),
                &self.session_id,
            )?;
        }
        let reference = reference.ok_or_else(|| SqliteJournalError::WebSourceNotFound {
            attempt_id: attempt_id.clone(),
            effect_id: effect_id.clone(),
        })?;
        let blob = web_source_cas_reference(&reference)?;
        if offset > reference.size_bytes {
            return Err(SqliteJournalError::WebSourceRangeOutOfBounds {
                offset,
                size_bytes: reference.size_bytes,
            });
        }

        let cached = {
            let cache = self
                .web_source_cache
                .entry
                .lock()
                .expect("web source cache lock is not poisoned");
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
                    .map_err(|error| SqliteJournalError::WebSourceReferenceInvalid {
                        detail: format!("retained web source is not UTF-8: {error}"),
                    })?
                    .into();
                let mut cache = self
                    .web_source_cache
                    .entry
                    .lock()
                    .expect("web source cache lock is not poisoned");
                *cache = Some(CachedWebSource {
                    digest: reference.digest.clone(),
                    size_bytes: reference.size_bytes,
                    text: Arc::clone(&text),
                });
                text
            }
        };

        let start = usize::try_from(offset).expect("bounded web source offsets fit usize");
        if !text.is_char_boundary(start) {
            return Err(SqliteJournalError::WebSourceInvalidByteOffset { offset });
        }
        let mut end = start.saturating_add(max_bytes as usize).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(WebSourcePage {
            reference,
            text: text[start..end].to_owned(),
            offset,
            next_offset: (end < text.len()).then_some(end as u64),
        })
    }
}

fn query_web_source(
    connection: &Connection,
    session_id: &SessionId,
    attempt_id: &ModelAttemptId,
    effect_id: &EffectId,
    max_event_sequence: Option<u64>,
    requesting_session_id: &SessionId,
) -> Result<Option<WebSourceReference>, SqliteJournalError> {
    let max_event_sequence = max_event_sequence
        .map(|value| to_sqlite_u64(value, "web source checkpoint event sequence"))
        .transpose()?;
    let row = connection
        .query_row(
            "SELECT digest_algorithm, digest, size_bytes, source_json
             FROM web_source_artifacts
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
                ))
            },
        )
        .optional()
        .map_err(map_sqlite)?;
    row.map(|(algorithm, digest, size, source)| {
        if algorithm != crate::CAS_DIGEST_ALGORITHM_V1 {
            return Err(SqliteJournalError::WebSourceReferenceInvalid {
                detail: "unsupported web source digest algorithm".to_owned(),
            });
        }
        let source = serde_json::from_str(&source).map_err(|error| {
            SqliteJournalError::WebSourceReferenceInvalid {
                detail: format!("invalid web source metadata: {error}"),
            }
        })?;
        Ok(WebSourceReference {
            digest,
            size_bytes: from_sqlite_u64(size, "web source size")?,
            source,
        })
    })
    .transpose()
}

pub(super) fn web_source_cas_reference(
    reference: &WebSourceReference,
) -> Result<CasBlobReferenceV1, SqliteJournalError> {
    let digest = Sha256Digest::from_lower_hex(&reference.digest).map_err(|_| {
        SqliteJournalError::WebSourceReferenceInvalid {
            detail: "web source digest is not lowercase SHA-256".to_owned(),
        }
    })?;
    CasBlobReferenceV1::new(
        digest,
        reference.size_bytes,
        "text/plain",
        CasSensitivity::Workspace,
    )
    .map_err(|error| SqliteJournalError::WebSourceReferenceInvalid {
        detail: error.to_string(),
    })
}

pub(super) fn insert_web_source_artifacts(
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
        let Some(reference) = result.web_source() else {
            continue;
        };
        if *outcome != EffectOutcome::Applied {
            return Err(SqliteJournalError::WebSourceReferenceInvalid {
                detail: "a web source requires an applied fetch effect".to_owned(),
            });
        }
        let blob = web_source_cas_reference(reference)?;
        insert_cas_blob(connection, &blob)?;
        let source_json = serde_json::to_string(&reference.source).map_err(|error| {
            SqliteJournalError::Codec {
                detail: error.to_string(),
            }
        })?;
        connection
            .execute(
                "INSERT INTO web_source_artifacts(
                    session_id, attempt_id, effect_id, digest_algorithm, digest,
                    size_bytes, source_json, recorded_event_sequence
                ) VALUES (?1, ?2, ?3, 'sha256', ?4, ?5, ?6, ?7)",
                params![
                    session_id.as_str(),
                    attempt_id.as_str(),
                    effect_id.as_str(),
                    reference.digest,
                    to_sqlite_u64(reference.size_bytes, "web source size")?,
                    source_json,
                    to_sqlite_u64(event_record.sequence().0, "web source event sequence")?,
                ],
            )
            .map_err(map_sqlite)?;
    }
    Ok(())
}
