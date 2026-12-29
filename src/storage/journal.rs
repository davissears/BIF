//! Prepared operation journal storage, deliberately not a sync endpoint.
//!
//! Coverage is global within a generation. Callers must not modify the same
//! connection while using a journal read snapshot. Activation is explicit
//! offline maintenance; all supported writers must participate before enabling.
//! The reusable availability guard is not scan/poll adapter enforcement.

use std::{collections::HashMap, fmt, num::NonZeroU32};

use rusqlite::{Connection, Transaction, params};

use crate::application::{
    AuthorizationRequest, DecodedSyncCursor, InvalidCursor, InvalidCursorReason, PageSize,
    SyncBatch, SyncInputError, SyncPrefix, SyncScan, prepare_scan_cursor, prepare_sync_cursor,
};
use crate::domain::ProjectId;

use super::ReadSnapshot;

/// Persisted independent 128-bit identity, rendered as lowercase hexadecimal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Generation(String);

impl Generation {
    pub fn parse(value: &str) -> Result<Self, JournalError> {
        if value.len() != 32
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(JournalError::InvalidMetadata);
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Durable store-global coverage, independent of retained rows or projects.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JournalMetadata {
    pub generation: Generation,
    pub retention_floor: i64,
    pub high_water: i64,
    pub sync_enabled: bool,
    pub bootstrap_required: bool,
}

/// One effective operation, not one component event or reconstructed summary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JournalChange {
    pub change_seq: i64,
    pub operation_id: String,
    pub item_id: String,
    pub project_id: String,
    pub item_revision: i64,
}

#[derive(Debug)]
pub enum JournalError {
    Sqlite(rusqlite::Error),
    InvalidMetadata,
    CorruptItem,
    StoreMismatch,
    GenerationMismatch,
    SyncDisabled,
    InvalidCoverage,
    ExpiredCoverage,
    SequenceExhausted,
}

impl fmt::Display for JournalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => write!(formatter, "SQLite journal error: {error}"),
            Self::CorruptItem => formatter.write_str("missing or inconsistent journal item"),
            Self::InvalidMetadata => formatter.write_str("missing or malformed journal metadata"),
            Self::StoreMismatch => formatter.write_str("journal store identity changed"),
            Self::GenerationMismatch => formatter.write_str("journal generation changed"),
            Self::SyncDisabled => formatter.write_str("sync disabled; activate source offline"),
            Self::InvalidCoverage => formatter.write_str("invalid or future journal coverage"),
            Self::ExpiredCoverage => formatter.write_str("journal coverage expired"),
            Self::SequenceExhausted => {
                formatter.write_str("journal sequence exhausted at i64::MAX")
            }
        }
    }
}

impl std::error::Error for JournalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for JournalError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

/// Independent draws for migration and every restore. Collision probability for
/// OS-random 128-bit draws is assumed negligible, not mathematically impossible.
/// SQLite randomblob is pseudo-random and is not used for this identity.
pub(super) fn fresh_generation() -> Result<Generation, super::MigrationError> {
    random_identity()
        .map(Generation)
        .map_err(super::MigrationError::GenerationRandomness)
}

/// An OS-random 128-bit identity as 32 lowercase hexadecimal digits.
pub(crate) fn random_identity() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)?;
    let mut identity = String::with_capacity(32);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        identity.push(char::from(HEX[usize::from(byte >> 4)]));
        identity.push(char::from(HEX[usize::from(byte & 15)]));
    }
    Ok(identity)
}

/// Migration-only initialization in the caller's schema transaction.
pub(super) fn initialize(connection: &Connection) -> Result<(), super::MigrationError> {
    let generation = fresh_generation()?;
    connection.execute(
        "INSERT INTO journal_metadata
         (singleton, generation, retention_floor, high_water, sync_enabled, bootstrap_required)
         VALUES (1, ?1, 0, 0, 0, 1)",
        [generation.as_str()],
    )?;
    Ok(())
}

/// Inspect only; never reconstruct H from MAX(change_seq) or repair metadata.
pub(super) fn read_metadata(connection: &Connection) -> Result<JournalMetadata, JournalError> {
    let mut statement = connection.prepare_cached(
        "SELECT singleton, generation, retention_floor, high_water, sync_enabled, bootstrap_required
         FROM journal_metadata LIMIT 2",
    )?;
    let mut rows = statement.query([])?;
    let row = rows.next()?.ok_or(JournalError::InvalidMetadata)?;
    let singleton: i64 = row.get(0)?;
    let generation = Generation::parse(&row.get::<_, String>(1)?)?;
    let retention_floor: i64 = row.get(2)?;
    let high_water: i64 = row.get(3)?;
    let sync_enabled: i64 = row.get(4)?;
    let bootstrap_required: i64 = row.get(5)?;
    if singleton != 1
        || retention_floor < 0
        || high_water < retention_floor
        || !matches!(sync_enabled, 0 | 1)
        || !matches!(bootstrap_required, 0 | 1)
        || rows.next()?.is_some()
    {
        return Err(JournalError::InvalidMetadata);
    }
    Ok(JournalMetadata {
        generation,
        retention_floor,
        high_water,
        sync_enabled: sync_enabled == 1,
        bootstrap_required: bootstrap_required == 1,
    })
}

/// Append in the caller's existing operation/audit/receipt transaction.
///
/// Identity and revision come from the operation, never the current item revision.
/// The insert trigger atomically advances H; this helper never commits, rolls back,
/// or activates the caller's transaction. Duplicate operations are rejected rather
/// than treated as idempotent replay (future writer adapters own replay/no-op rules).
/// Allocation stops at i64::MAX; u64 wire representability is not a SQLite limit.
pub fn append_change(
    transaction: &Transaction<'_>,
    operation_id: &str,
) -> Result<i64, JournalError> {
    if read_metadata(transaction)?.high_water == i64::MAX {
        return Err(JournalError::SequenceExhausted);
    }
    Ok(transaction
        .prepare_cached(
            "INSERT INTO change_journal (operation_id, item_id, project_id, item_revision)
         SELECT o.operation_id, o.item_id, i.project_id, o.item_revision
         FROM operations o JOIN items i ON i.item_id = o.item_id
         WHERE o.operation_id = ?1 RETURNING change_seq",
        )?
        .query_row([operation_id], |row| row.get(0))?)
}

/// Exact storage selection query, exposed only for structural/VM-step evidence.
#[doc(hidden)]
pub const JOURNAL_RANGE_SQL: &str =
    "SELECT change_seq, operation_id, item_id, project_id, item_revision
     FROM change_journal WHERE project_id = ?1 AND change_seq > ?2 AND change_seq <= ?3
     ORDER BY change_seq LIMIT ?4";

/// Owns a read transaction, or reuses the caller's outer ReadSnapshot transaction.
/// The metadata SELECT in begin establishes the snapshot before any row selection.
pub struct JournalSnapshot<'connection> {
    snapshot: ReadSnapshot<'connection>,
    metadata: JournalMetadata,
    store_id: String,
}

impl<'connection> JournalSnapshot<'connection> {
    pub fn begin(connection: &'connection Connection) -> Result<Self, JournalError> {
        let snapshot = ReadSnapshot::begin(connection)?;
        let metadata = read_metadata(&snapshot)?;
        let store_id = super::read_store_identity(&snapshot)?;
        Ok(Self {
            snapshot,
            metadata,
            store_id,
        })
    }

    pub fn metadata(&self) -> &JournalMetadata {
        &self.metadata
    }

    pub fn store_id(&self) -> &str {
        &self.store_id
    }

    /// Caller authorizes first, then supplies decoded source identity (or None
    /// for an initial scan). Wrong store/generation precedes disabled service.
    /// Identity, availability, coverage and row reads use this same snapshot.
    /// This guard neither decodes cursors nor enforces wire/adapter policy;
    /// raw journal inspection remains available while service is disabled.
    pub fn require_sync(&self, source: Option<(&str, &Generation)>) -> Result<(), JournalError> {
        if let Some((store_id, generation)) = source {
            if store_id != self.store_id {
                return Err(JournalError::StoreMismatch);
            }
            if generation != &self.metadata.generation {
                return Err(JournalError::GenerationMismatch);
            }
        }
        if !self.metadata.sync_enabled {
            return Err(JournalError::SyncDisabled);
        }
        Ok(())
    }

    fn validate_range(
        &self,
        generation: &Generation,
        covered_through: i64,
        high_water: i64,
    ) -> Result<(), JournalError> {
        if generation != &self.metadata.generation {
            return Err(JournalError::GenerationMismatch);
        }
        if covered_through < 0
            || high_water < covered_through
            || high_water > self.metadata.high_water
        {
            return Err(JournalError::InvalidCoverage);
        }
        if covered_through < self.metadata.retention_floor {
            return Err(JournalError::ExpiredCoverage);
        }
        Ok(())
    }

    fn sync_window(
        &self,
        project: &ProjectId,
        cursor: DecodedSyncCursor,
    ) -> Result<SyncWindow, SyncCursorError> {
        self.require_sync(Some((&cursor.store_id, &cursor.generation)))?;
        if &cursor.project != project {
            return Err(SyncCursorError::InvalidCursor(InvalidCursor(
                InvalidCursorReason::WrongQuery,
            )));
        }
        let high_water = cursor.high_water.unwrap_or(self.metadata.high_water);
        self.validate_range(&cursor.generation, cursor.through, high_water)?;
        Ok(SyncWindow {
            covered_through: cursor.through,
            high_water,
        })
    }

    /// Validate generation and F <= C <= H <= durable H before selecting (C,H].
    /// F==C is valid; the floor remains global even for an empty project.
    /// This returns raw bounded rows only: no coalescing, hydration, wire or cursors.
    pub fn select_range(
        &self,
        generation: &Generation,
        project: &ProjectId,
        covered_through: i64,
        high_water: i64,
        limit: NonZeroU32,
    ) -> Result<Vec<JournalChange>, JournalError> {
        self.validate_range(generation, covered_through, high_water)?;
        Ok(self
            .snapshot
            .prepare_cached(JOURNAL_RANGE_SQL)?
            .query_map(
                params![
                    project.as_str(),
                    covered_through,
                    high_water,
                    i64::from(limit.get())
                ],
                |row| {
                    Ok(JournalChange {
                        change_seq: row.get(0)?,
                        operation_id: row.get(1)?,
                        item_id: row.get(2)?,
                        project_id: row.get(3)?,
                        item_revision: row.get(4)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Ends an owned snapshot; an outer caller transaction is never committed.
    pub fn finish(self) -> Result<(), JournalError> {
        Ok(self.snapshot.commit()?)
    }
}

#[derive(Debug)]
pub enum SyncCursorError {
    Unauthorized,
    InvalidCursor(InvalidCursor),
    SyncDisabled,
    Storage(JournalError),
}

impl fmt::Display for SyncCursorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("unauthorized sync request"),
            Self::InvalidCursor(error) => write!(f, "invalid sync cursor ({})", error.reason()),
            Self::SyncDisabled => f.write_str("sync disabled"),
            Self::Storage(_) => f.write_str("failed to read sync journal"),
        }
    }
}

impl std::error::Error for SyncCursorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            _ => None,
        }
    }
}

impl From<JournalError> for SyncCursorError {
    fn from(error: JournalError) -> Self {
        use InvalidCursorReason::*;
        let reason = match error {
            JournalError::StoreMismatch => WrongStore,
            JournalError::GenerationMismatch => WrongGeneration,
            JournalError::ExpiredCoverage => Expired,
            // Parsing already checked nonnegative, ordered positions.
            JournalError::InvalidCoverage => FuturePosition,
            JournalError::SyncDisabled => return Self::SyncDisabled,
            other => return Self::Storage(other),
        };
        Self::InvalidCursor(InvalidCursor(reason))
    }
}

impl From<SyncInputError> for SyncCursorError {
    fn from(error: SyncInputError) -> Self {
        match error {
            SyncInputError::Unauthorized => Self::Unauthorized,
            SyncInputError::InvalidCursor(error) => Self::InvalidCursor(error),
        }
    }
}

impl From<super::ItemStorageError> for JournalError {
    fn from(error: super::ItemStorageError) -> Self {
        match error {
            super::ItemStorageError::Sqlite(error) => Self::Sqlite(error),
            super::ItemStorageError::InvalidPersistedData { .. } => Self::CorruptItem,
        }
    }
}

/// Each page reads live summaries. Replay from the first snapshot's H covers
/// concurrent edits and inserts on either side of the immutable boundary.
pub fn scan_sync_page(
    connection: &Connection,
    authorization: &AuthorizationRequest<'_>,
    project: &ProjectId,
    token: Option<&str>,
    limit: PageSize,
) -> Result<SyncScan, SyncCursorError> {
    let cursor = prepare_scan_cursor(authorization, token)?;
    let snapshot = JournalSnapshot::begin(connection)?;
    let (start, after) = match cursor {
        Some((cursor, id)) => (
            snapshot.sync_window(project, cursor)?.covered_through,
            Some(id),
        ),
        None => {
            snapshot.require_sync(None)?;
            (snapshot.metadata().high_water, None)
        }
    };
    let page = super::projection_reads::scan_summaries(
        &snapshot.snapshot,
        project,
        after.as_ref(),
        limit.get(),
    )
    .map_err(JournalError::from)?;
    let batch = SyncScan {
        store_id: snapshot.store_id().to_owned(),
        generation: snapshot.metadata().generation.as_str().to_owned(),
        project: project.clone(),
        start,
        page,
    };
    snapshot.finish()?;
    Ok(batch)
}

/// Global coverage validated for one read snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncWindow {
    pub covered_through: i64,
    pub high_water: i64,
}

/// Resolve coverage only. Row selection must share the snapshot used by sync_window.
pub fn resolve_sync_cursor(
    connection: &Connection,
    authorization: &AuthorizationRequest<'_>,
    project: &ProjectId,
    token: &str,
) -> Result<SyncWindow, SyncCursorError> {
    let (snapshot, window) = begin_sync_window(connection, authorization, project, token)?;
    snapshot.finish()?;
    Ok(window)
}

/// Keep the validated snapshot open for selection and subsequent hydration.
fn begin_sync_window<'a>(
    connection: &'a Connection,
    authorization: &AuthorizationRequest<'_>,
    project: &ProjectId,
    token: &str,
) -> Result<(JournalSnapshot<'a>, SyncWindow), SyncCursorError> {
    let cursor = prepare_sync_cursor(authorization, token)?;
    let snapshot = JournalSnapshot::begin(connection)?;
    let window = snapshot.sync_window(project, cursor)?;
    Ok((snapshot, window))
}

/// A bounded prefix and its last change per item in first-seen order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedJournalWindow {
    pub window: SyncWindow,
    pub consumed: Vec<JournalChange>,
    pub coalesced: Vec<JournalChange>,
    pub through: i64,
    pub complete: bool,
}

impl SelectedJournalWindow {
    fn from_matches(window: SyncWindow, mut consumed: Vec<JournalChange>, limit: PageSize) -> Self {
        let complete = consumed.len() <= limit.get();
        consumed.truncate(limit.get());
        let through = if complete {
            window.high_water
        } else {
            consumed[limit.get() - 1].change_seq
        };

        let mut positions = HashMap::new();
        let mut coalesced = Vec::new();
        for change in &consumed {
            let index = *positions
                .entry(change.item_id.as_str())
                .or_insert(coalesced.len());
            if index == coalesced.len() {
                coalesced.push(change.clone());
            } else {
                coalesced[index] = change.clone();
            }
        }
        Self {
            window,
            consumed,
            coalesced,
            through,
            complete,
        }
    }
}

/// Read at most one additional matching row to determine global coverage.
pub fn select_sync_window(
    connection: &Connection,
    authorization: &AuthorizationRequest<'_>,
    project: &ProjectId,
    token: &str,
    request_limit: PageSize,
    journal_limit: PageSize,
) -> Result<SelectedJournalWindow, SyncCursorError> {
    let (snapshot, selected) = begin_selected_sync_window(
        connection,
        authorization,
        project,
        token,
        request_limit,
        journal_limit,
    )?;
    snapshot.finish()?;
    Ok(selected)
}

/// Storage siblings can hydrate items on the same `&Connection` and read
/// `snapshot.store_id()` before calling `snapshot.finish()` to keep all reads consistent.
pub(super) fn begin_selected_sync_window<'a>(
    connection: &'a Connection,
    authorization: &AuthorizationRequest<'_>,
    project: &ProjectId,
    token: &str,
    request_limit: PageSize,
    journal_limit: PageSize,
) -> Result<(JournalSnapshot<'a>, SelectedJournalWindow), SyncCursorError> {
    let (snapshot, window) = begin_sync_window(connection, authorization, project, token)?;
    let limit = std::cmp::min_by_key(request_limit, journal_limit, |size| size.get());
    let matches = if window.covered_through == window.high_water {
        Vec::new()
    } else {
        let with_sentinel = u32::try_from(limit.get() + 1)
            .ok()
            .and_then(NonZeroU32::new)
            .expect("page size is at most 100");
        snapshot.select_range(
            &snapshot.metadata().generation,
            project,
            window.covered_through,
            window.high_water,
            with_sentinel,
        )?
    };
    let selected = SelectedJournalWindow::from_matches(window, matches, limit);
    Ok((snapshot, selected))
}

/// Select and validate all replacements before releasing the read snapshot.
pub fn hydrate_sync_window(
    connection: &Connection,
    authorization: &AuthorizationRequest<'_>,
    project: &ProjectId,
    token: &str,
    request_limit: PageSize,
    journal_limit: PageSize,
) -> Result<SyncBatch, SyncCursorError> {
    let (snapshot, selected) = begin_selected_sync_window(
        connection,
        authorization,
        project,
        token,
        request_limit,
        journal_limit,
    )?;
    let mut current = super::projection_reads::sync_summaries(
        &snapshot.snapshot,
        selected
            .coalesced
            .iter()
            .map(|change| change.item_id.as_str()),
    )
    .map_err(JournalError::from)?;
    let mut summaries = Vec::with_capacity(current.len());
    let mut revisions = HashMap::new();
    let mut prefixes = Vec::with_capacity(selected.consumed.len());
    for change in &selected.consumed {
        let id = change.item_id.as_str();
        if let Some(summary) = current.remove(id) {
            if summary.id.project() != project {
                return Err(JournalError::CorruptItem.into());
            }
            revisions.insert(id, summary.revision.get());
            summaries.push(summary);
        }
        let revision = revisions.get(id).ok_or(JournalError::CorruptItem)?;
        if change.project_id != project.as_str()
            || change.item_revision <= 0
            || *revision < change.item_revision as u64
        {
            return Err(JournalError::CorruptItem.into());
        }
        prefixes.push(SyncPrefix {
            through: change.change_seq,
            distinct: summaries.len(),
        });
    }
    // Only the full selection can cover trailing gaps or other projects.
    if let Some(last) = prefixes.last_mut() {
        last.through = selected.through;
    } else {
        prefixes.push(SyncPrefix {
            through: selected.through,
            distinct: 0,
        });
    }
    let batch = SyncBatch {
        store_id: snapshot.store_id().to_owned(),
        generation: snapshot.metadata().generation.as_str().to_owned(),
        project: project.clone(),
        source_checkpoint: token.to_owned(),
        high_water: selected.window.high_water,
        summaries,
        prefixes,
    };
    snapshot.finish()?;
    Ok(batch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::PageSize;

    #[test]
    fn gapped_matches_advance_to_last_consumed_then_high_water() {
        let change = |change_seq| JournalChange {
            change_seq,
            operation_id: format!("op-{change_seq}"),
            item_id: format!("item-{change_seq}"),
            project_id: "project".into(),
            item_revision: 1,
        };
        let window = SyncWindow {
            covered_through: 0,
            high_water: 20,
        };
        let limit = PageSize::new(2).unwrap();
        let first = SelectedJournalWindow::from_matches(
            window,
            vec![change(2), change(7), change(15)],
            limit,
        );
        assert_eq!(first.consumed, [change(2), change(7)]);
        assert_eq!(first.coalesced, first.consumed);
        assert_eq!(first.through, 7);
        assert!(!first.complete);

        let last = SelectedJournalWindow::from_matches(
            SyncWindow {
                covered_through: first.through,
                ..window
            },
            vec![change(15)],
            limit,
        );
        assert_eq!(last.consumed, [change(15)]);
        assert_eq!(last.coalesced, last.consumed);
        assert_eq!(last.through, 20);
        assert!(last.complete);
    }
}
