use super::*;
use rusqlite::{Row, Statement, types::ValueRef};

#[cfg(test)]
thread_local! {
    pub(super) static REPLAYS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A single open may reuse the local replay from its read-only preflight.
/// The database connection and all other checks belong to the new open.
pub struct JournalOpen {
    session_id: SessionId,
    checked: Option<Box<CheckedReplay>>,
}

impl From<SessionId> for JournalOpen {
    fn from(session_id: SessionId) -> Self {
        Self {
            session_id,
            checked: None,
        }
    }
}

impl JournalOpen {
    pub fn preflight<T>(
        path: &Path,
        session_id: SessionId,
        inspect: impl FnOnce(&SqliteRuntimeJournal) -> T,
    ) -> Result<(T, Self), SqliteJournalError> {
        let mut digest = Sha256::new();
        let mut journal = SqliteRuntimeJournal::open_snapshot(
            path,
            session_id.clone(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
            Replay::Capture(&mut digest),
        )?;
        let result = inspect(&journal);
        // Ancestor prefixes have their own checkpoint boundaries. Rebuild them
        // from the locked snapshot, even if the child's records are unchanged.
        let inherited = journal.inherited_ledger_entries();
        journal.ledger.entries.drain(..inherited);
        let checked = CheckedReplay {
            initial: journal.initial,
            digest: digest.finalize().into(),
            records: journal.records,
            state: ReplayedRuntimeState {
                projection: journal.projection,
                ledger: journal.ledger.entries,
            },
        };
        Ok((
            result,
            Self {
                session_id,
                checked: Some(Box::new(checked)),
            },
        ))
    }

    pub fn open(self, path: &Path) -> Result<SqliteRuntimeJournal, SqliteJournalError> {
        let journal = SqliteRuntimeJournal::open_snapshot(
            path,
            self.session_id,
            OpenFlags::SQLITE_OPEN_READ_WRITE,
            self.checked.map_or(Replay::Normal, Replay::Recheck),
        )?;
        configure_connection(&journal.connection)?;
        Ok(journal)
    }
}

pub(super) enum Replay<'a> {
    Normal,
    Capture(&'a mut Sha256),
    Recheck(Box<CheckedReplay>),
}

pub(super) struct CheckedReplay {
    pub initial: SessionState,
    digest: [u8; 32],
    pub records: Vec<ExecutionTransaction>,
    pub state: ReplayedRuntimeState,
}

impl CheckedReplay {
    pub fn matches<'db>(
        &self,
        commands: &[(String, i64, i64, i64, i64)],
        events: &mut Statement<'db>,
        ledger: &mut Statement<'db>,
    ) -> Result<bool, SqliteJournalError> {
        if commands.len() != self.records.len() {
            return Ok(false);
        }
        let mut digest = Sha256::new();
        for ((id, base, next, event_count, ledger_count), record) in
            commands.iter().zip(&self.records)
        {
            if id != record.command_id().as_str()
                || *base != record.base_revision().0 as i64
                || *next != record.next_revision().0 as i64
                || *event_count != record.events().len() as i64
                || *ledger_count != record.ledger().len() as i64
            {
                return Ok(false);
            }
            for (statement, count) in [(&mut *events, *event_count), (&mut *ledger, *ledger_count)]
            {
                let mut rows = statement
                    .query(params![self.initial.session_id().as_str(), id])
                    .map_err(map_sqlite)?;
                let mut seen = 0;
                while let Some(row) = rows.next().map_err(map_sqlite)? {
                    hash_row(&mut digest, row).map_err(map_sqlite)?;
                    seen += 1;
                }
                if seen != count {
                    return Ok(false);
                }
            }
        }
        Ok(self.digest == <[u8; 32]>::from(digest.finalize()))
    }
}

// Use the exact SELECTs used by the decoder. Command order and both child
// counts are checked separately, so each column has a fixed position. Include
// the SQLite type and byte length to distinguish NULL, empty and adjacent text.
pub(super) fn hash_row(digest: &mut Sha256, row: &Row<'_>) -> rusqlite::Result<()> {
    for index in 0..row.as_ref().column_count() {
        match row.get_ref(index)? {
            ValueRef::Null => digest.update([0]),
            ValueRef::Integer(value) => {
                digest.update([1]);
                digest.update(value.to_le_bytes());
            }
            ValueRef::Text(value) => {
                digest.update([2]);
                digest.update((value.len() as u64).to_le_bytes());
                digest.update(value);
            }
            other => {
                return Err(rusqlite::Error::InvalidColumnType(
                    index,
                    row.as_ref().column_name(index)?.to_owned(),
                    other.data_type(),
                ));
            }
        }
    }
    Ok(())
}
