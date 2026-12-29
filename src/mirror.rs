//! Standalone durable client mirror of one project's item summaries.
//!
//! The mirror consumes typed scan and poll pages from a [`SyncSource`] and
//! persists them in its own SQLite file, separate from any task ledger.

mod ownership;
mod store;

use std::{collections::BTreeSet, error::Error, fmt, io, path::Path};

use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};

use crate::{
    application::{ItemSummary, PageSize, SUMMARY_SCHEMA_VERSION},
    domain::{ItemId, ProjectId, Revision},
    limits::{MAX_CURSOR_BYTES, MAXIMUM_RESPONSE_BYTES},
    storage::journal::random_identity,
};
use ownership::{MirrorPath, Ownership, WriterLock};
use store::{Phase, Slot, StoredBaseline, Window};

/// SQLite `application_id` of a mirror file (`"BIFM"`).
pub const MIRROR_APPLICATION_ID: i32 = 0x4249_464D;
/// SQLite `user_version` of the current mirror schema.
pub const MIRROR_SCHEMA_VERSION: i64 = 1;

/// A nonempty, bounded source token, compared only for equality.
#[derive(Clone, Eq, PartialEq)]
pub struct OpaqueToken(String);

impl OpaqueToken {
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidToken> {
        let value = value.into();
        if value.is_empty() || value.len() > MAX_CURSOR_BYTES {
            return Err(InvalidToken);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for OpaqueToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OpaqueToken(<redacted>)")
    }
}

/// The token was empty or longer than [`MAX_CURSOR_BYTES`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidToken;

impl fmt::Display for InvalidToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "opaque token must contain between 1 and {MAX_CURSOR_BYTES} bytes"
        )
    }
}

impl Error for InvalidToken {}

/// The complete replacement state of one item at one revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Replacement {
    Upsert(ItemSummary),
    /// Not emitted by current sources; reserved for item deletion.
    Tombstone {
        id: ItemId,
        revision: Revision,
    },
}

impl Replacement {
    fn id(&self) -> &ItemId {
        match self {
            Self::Upsert(item) => &item.id,
            Self::Tombstone { id, .. } => id,
        }
    }

    fn revision(&self) -> Revision {
        match self {
            Self::Upsert(item) => item.revision,
            Self::Tombstone { revision, .. } => *revision,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanPage {
    pub schema_version: u32,
    pub items: Vec<ItemSummary>,
    pub next_cursor: Option<OpaqueToken>,
    pub sync_start_cursor: OpaqueToken,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PollPage {
    pub schema_version: u32,
    pub source_checkpoint: OpaqueToken,
    pub high_water: i64,
    pub through: i64,
    pub complete: bool,
    pub replacements: Vec<Replacement>,
    pub next_cursor: OpaqueToken,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SourcePage {
    Scan(ScanPage),
    Poll(PollPage),
}

/// A transport-neutral supplier of scan and poll pages.
pub trait SyncSource {
    type Error;

    fn scan(
        &mut self,
        project: &ProjectId,
        cursor: Option<&OpaqueToken>,
        limit: PageSize,
    ) -> Result<ScanPage, Self::Error>;

    fn poll(
        &mut self,
        project: &ProjectId,
        checkpoint: &OpaqueToken,
        limit: PageSize,
    ) -> Result<PollPage, Self::Error>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SourceRequest {
    Scan { cursor: Option<OpaqueToken> },
    Poll { checkpoint: OpaqueToken },
}

/// The persisted state a response must still match to be accepted.
#[derive(Clone, Debug)]
pub struct PendingRequest {
    attempt: String,
    published: Option<String>,
    staging: Option<String>,
    request: SourceRequest,
    limit: PageSize,
}

impl PendingRequest {
    pub fn request(&self) -> &SourceRequest {
        &self.request
    }
}

/// The committed effect of one delivered page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Acceptance {
    /// The request was stale; nothing changed.
    Discarded,
    /// The page was applied and more pages are required.
    Advanced,
    /// The published baseline reached the poll's high-water mark.
    CaughtUp,
    /// The staged baseline caught up and replaced the published one.
    Published,
}

/// The single writer of a mirror file.
#[derive(Debug)]
pub struct MirrorWriter {
    // Declared first: the connection must close before the lock is released.
    connection: Connection,
    ownership: Ownership,
    project: ProjectId,
    /// An attempt that `step` gave up on but could not clear from the database.
    /// Nobody holds its request, so the next one may replace it.
    unreleased: Option<String>,
}

impl MirrorWriter {
    /// Opens or creates the mirror at `path`, whose directory must exist.
    ///
    /// Any request left pending by an earlier owner is retired; a staged baseline
    /// is kept and can resume.
    pub fn open(path: impl AsRef<Path>, project: &ProjectId) -> Result<Self, MirrorError> {
        let path = MirrorPath::resolve(path.as_ref())?;
        // Before locking, so that nothing is created beside a foreign file.
        if path.inspect()?.is_some() {
            store::check_application(path.database())?;
        }
        let lock = WriterLock::acquire(&path)?;
        let identity = match path.inspect()? {
            Some(identity) => identity,
            None => {
                store::create(&path, project)?;
                path.inspect()?.ok_or(MirrorError::OwnershipLost)?
            }
        };
        let ownership = Ownership {
            lock,
            database: path.database().to_owned(),
            identity,
        };
        let mut connection = store::open_writer(path.database(), project)?;
        let transaction = begin_write(&mut connection, &ownership)?;
        store::save_attempt(&transaction, None)?;
        transaction.commit()?;
        Ok(Self {
            connection,
            ownership,
            project: project.clone(),
            unreleased: None,
        })
    }

    /// Replaces any staged baseline with a fresh one, keeping the published one.
    pub fn begin_bootstrap(&mut self) -> Result<(), MirrorError> {
        let transaction = begin_write(&mut self.connection, &self.ownership)?;
        require_no_active_request(&store::load_attempt(&transaction)?, &self.unreleased)?;
        store::save_attempt(&transaction, None)?;
        store::restart_staging(&transaction)?;
        transaction.commit()?;
        self.unreleased = None;
        Ok(())
    }

    /// Records the next source request, which stays active until it is accepted
    /// or abandoned, or the mirror is reopened.
    pub fn begin_request(&mut self, limit: PageSize) -> Result<PendingRequest, MirrorError> {
        let transaction = begin_write(&mut self.connection, &self.ownership)?;
        let state = PersistedState::load(&transaction)?;
        require_no_active_request(&state.attempt, &self.unreleased)?;
        let target = state.target().ok_or(MirrorError::BootstrapRequired)?;
        target.require_intact(&transaction)?;
        let pending = PendingRequest {
            attempt: random_identity().map_err(MirrorError::Randomness)?,
            published: baseline_id(&state.published),
            staging: baseline_id(&state.staging),
            request: target.request()?,
            limit,
        };
        store::save_attempt(&transaction, Some(&pending.attempt))?;
        transaction.commit()?;
        self.unreleased = None;
        Ok(pending)
    }

    /// Applies one page and its checkpoint in a single transaction.
    ///
    /// On error nothing changes and the request stays active, so the caller can
    /// deliver another page for it or abandon it.
    pub fn accept(
        &mut self,
        pending: &PendingRequest,
        page: SourcePage,
    ) -> Result<Acceptance, MirrorError> {
        let transaction = begin_write(&mut self.connection, &self.ownership)?;
        let state = PersistedState::load(&transaction)?;
        if !state.matches(pending)? {
            return Ok(Acceptance::Discarded);
        }
        let mut target = state.into_target().ok_or(MirrorError::BootstrapRequired)?;
        target.require_intact(&transaction)?;
        let acceptance = match (&pending.request, page) {
            (SourceRequest::Scan { cursor }, SourcePage::Scan(page)) => {
                let boundary = target.greatest_id(&transaction, &self.project)?;
                validate_scan(&page, cursor.as_ref(), &target, boundary.as_ref())?;
                accept_scan(
                    &transaction,
                    &mut target,
                    page,
                    &self.project,
                    pending.limit,
                )?
            }
            (SourceRequest::Poll { checkpoint }, SourcePage::Poll(page)) => {
                validate_poll(&page, checkpoint, target.window)?;
                accept_poll(
                    &transaction,
                    &mut target,
                    page,
                    &self.project,
                    pending.limit,
                )?
            }
            _ => {
                return Err(MirrorError::InvalidPage(
                    "page kind does not match the request",
                ));
            }
        };
        target.save(&transaction)?;
        store::save_attempt(&transaction, None)?;
        transaction.commit()?;
        Ok(acceptance)
    }

    /// Returns false when the request was stale and nothing changed.
    pub fn abandon(&mut self, pending: &PendingRequest) -> Result<bool, MirrorError> {
        let transaction = begin_write(&mut self.connection, &self.ownership)?;
        if !PersistedState::load(&transaction)?.matches(pending)? {
            return Ok(false);
        }
        store::save_attempt(&transaction, None)?;
        transaction.commit()?;
        Ok(true)
    }

    /// Performs one request against `source` and accepts its response.
    ///
    /// A failed request is released, so the next step starts a new one. If the
    /// release cannot be written either, the next request or bootstrap completes it.
    pub fn step<S: SyncSource>(
        &mut self,
        source: &mut S,
        limit: PageSize,
    ) -> Result<Acceptance, StepError<S::Error>> {
        let pending = self.begin_request(limit).map_err(StepError::Mirror)?;
        let response = match pending.request() {
            SourceRequest::Scan { cursor } => source
                .scan(&self.project, cursor.as_ref(), limit)
                .map(SourcePage::Scan),
            SourceRequest::Poll { checkpoint } => source
                .poll(&self.project, checkpoint, limit)
                .map(SourcePage::Poll),
        };
        let result = response
            .map_err(StepError::Source)
            .and_then(|page| self.accept(&pending, page).map_err(StepError::Mirror));
        // The first failure is the useful one, so a second is only remembered.
        if result.is_err() && self.abandon(&pending).is_err() {
            self.unreleased = Some(pending.attempt);
        }
        result
    }
}

/// Starts a write transaction, proving ownership once no other can commit.
fn begin_write<'connection>(
    connection: &'connection mut Connection,
    ownership: &Ownership,
) -> Result<Transaction<'connection>, MirrorError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate);
    // Lost ownership explains any failure to begin, so it is reported first.
    ownership.verify()?;
    Ok(transaction?)
}

/// Refuses to replace a request that a caller may still hold.
fn require_no_active_request(
    attempt: &Option<String>,
    unreleased: &Option<String>,
) -> Result<(), MirrorError> {
    if attempt.is_some() && attempt != unreleased {
        return Err(MirrorError::RequestActive);
    }
    Ok(())
}

struct PersistedState {
    attempt: Option<String>,
    published: Option<StoredBaseline>,
    staging: Option<StoredBaseline>,
}

impl PersistedState {
    fn load(connection: &Connection) -> Result<Self, MirrorError> {
        Ok(Self {
            attempt: store::load_attempt(connection)?,
            published: StoredBaseline::load(connection, Slot::Published)?,
            staging: StoredBaseline::load(connection, Slot::Staging)?,
        })
    }

    /// The baseline being advanced: a rebuild pauses the published one.
    fn target(&self) -> Option<&StoredBaseline> {
        self.staging.as_ref().or(self.published.as_ref())
    }

    fn into_target(self) -> Option<StoredBaseline> {
        self.staging.or(self.published)
    }

    fn matches(&self, pending: &PendingRequest) -> Result<bool, MirrorError> {
        if self.attempt.as_ref() != Some(&pending.attempt)
            || baseline_id(&self.published) != pending.published
            || baseline_id(&self.staging) != pending.staging
        {
            return Ok(false);
        }
        match self.target() {
            Some(target) => Ok(target.request()? == pending.request),
            None => Ok(false),
        }
    }
}

fn baseline_id(baseline: &Option<StoredBaseline>) -> Option<String> {
    baseline.as_ref().map(|baseline| baseline.id.clone())
}

fn accept_scan(
    connection: &Connection,
    target: &mut StoredBaseline,
    page: ScanPage,
    project: &ProjectId,
    limit: PageSize,
) -> Result<Acceptance, MirrorError> {
    let replacements: Vec<_> = page.items.into_iter().map(Replacement::Upsert).collect();
    validate_replacements(page.schema_version, &replacements, project, limit)?;
    for replacement in &replacements {
        target.apply(connection, replacement)?;
    }
    if page.next_cursor.is_none() {
        // Replay everything that changed during the scan before publishing.
        target.phase = Phase::CatchingUp;
        target.cursor = Some(page.sync_start_cursor.clone());
    } else {
        target.cursor = page.next_cursor;
    }
    target.start = Some(page.sync_start_cursor);
    Ok(Acceptance::Advanced)
}

fn accept_poll(
    connection: &Connection,
    target: &mut StoredBaseline,
    page: PollPage,
    project: &ProjectId,
    limit: PageSize,
) -> Result<Acceptance, MirrorError> {
    validate_replacements(page.schema_version, &page.replacements, project, limit)?;
    for replacement in &page.replacements {
        target.apply(connection, replacement)?;
    }
    target.cursor = Some(page.next_cursor);
    if !page.complete {
        target.window = Some(Window {
            through: page.through,
            high_water: page.high_water,
        });
        return Ok(Acceptance::Advanced);
    }
    target.window = None;
    if target.slot == Slot::Published {
        return Ok(Acceptance::CaughtUp);
    }
    store::delete_slot(connection, Slot::Published)?;
    target.slot = Slot::Published;
    target.phase = Phase::Complete;
    Ok(Acceptance::Published)
}

fn require(condition: bool, reason: &'static str) -> Result<(), MirrorError> {
    condition
        .then_some(())
        .ok_or(MirrorError::InvalidPage(reason))
}

/// Checks that need only the page, its request limit and the mirror's project.
fn validate_replacements(
    schema_version: u32,
    replacements: &[Replacement],
    project: &ProjectId,
    limit: PageSize,
) -> Result<(), MirrorError> {
    require(
        schema_version == SUMMARY_SCHEMA_VERSION,
        "unsupported summary schema version",
    )?;
    require(
        replacements.len() <= limit.get(),
        "page exceeds the requested limit",
    )?;
    let mut ids = BTreeSet::new();
    let mut title_bytes = 0;
    for replacement in replacements {
        let id = replacement.id();
        require(id.project() == project, "item belongs to another project")?;
        require(ids.insert(id), "item appears more than once")?;
        if let Replacement::Upsert(item) = replacement {
            require(!item.title.is_empty(), "item title is empty")?;
            title_bytes += item.title.len();
        }
    }
    require(
        title_bytes <= MAXIMUM_RESPONSE_BYTES,
        "titles exceed the response budget",
    )
}

fn validate_scan(
    page: &ScanPage,
    cursor: Option<&OpaqueToken>,
    target: &StoredBaseline,
    boundary: Option<&ItemId>,
) -> Result<(), MirrorError> {
    require(
        target
            .start
            .as_ref()
            .is_none_or(|start| *start == page.sync_start_cursor),
        "scan start changed between pages",
    )?;
    let ids = || page.items.iter().map(|item| &item.id);
    require(
        boundary.into_iter().chain(ids()).is_sorted_by(|a, b| a < b),
        "scan items are not in ascending order",
    )?;
    if let Some(next) = &page.next_cursor {
        require(!page.items.is_empty(), "scan continuation has no items")?;
        require(Some(next) != cursor, "scan continuation repeats its cursor")?;
    }
    Ok(())
}

/// Requires strict progress, so a faulty source fails instead of looping.
fn validate_poll(
    page: &PollPage,
    checkpoint: &OpaqueToken,
    window: Option<Window>,
) -> Result<(), MirrorError> {
    require(
        page.source_checkpoint == *checkpoint,
        "poll answers a different checkpoint",
    )?;
    require(
        (0..=page.high_water).contains(&page.through),
        "poll coverage is out of range",
    )?;
    require(
        page.complete == (page.through == page.high_water),
        "poll completion contradicts its coverage",
    )?;
    if let Some(window) = window {
        require(
            page.high_water == window.high_water,
            "poll high water changed between pages",
        )?;
        require(
            page.through > window.through,
            "poll coverage did not advance",
        )?;
    }
    require(
        page.complete || !page.replacements.is_empty(),
        "incomplete poll has no replacements",
    )?;
    let unchanged = page.complete && page.replacements.is_empty() && window.is_none();
    require(
        unchanged || page.next_cursor != *checkpoint,
        "poll with progress repeats its checkpoint",
    )
}

/// A complete published baseline.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Baseline {
    pub identity: String,
    pub checkpoint: OpaqueToken,
    pub items: Vec<ItemSummary>,
}

/// A read-only view of a mirror file, usable while a writer owns it.
#[derive(Debug)]
pub struct MirrorReader {
    connection: Connection,
    project: ProjectId,
}

impl MirrorReader {
    /// Opens an existing mirror; an absent one is an error and is not created.
    pub fn open(path: impl AsRef<Path>, project: &ProjectId) -> Result<Self, MirrorError> {
        let path = MirrorPath::resolve(path.as_ref())?;
        path.inspect()?
            .ok_or_else(|| MirrorError::Io(io::ErrorKind::NotFound.into()))?;
        store::check_application(path.database())?;
        Ok(Self {
            connection: store::open_reader(path.database(), project)?,
            project: project.clone(),
        })
    }

    /// Reads the published baseline in one read transaction, with its items in
    /// `(requester, sequence)` order.
    ///
    /// During an incomplete poll this is the intermediate, already durable state.
    pub fn read(&self) -> Result<Baseline, MirrorError> {
        let transaction = self.connection.unchecked_transaction()?;
        let baseline = StoredBaseline::load(&transaction, Slot::Published)?
            .ok_or(MirrorError::BootstrapRequired)?;
        baseline.require_intact(&transaction)?;
        Ok(Baseline {
            checkpoint: baseline.checkpoint()?,
            items: baseline.items(&transaction, &self.project)?,
            identity: baseline.id,
        })
    }
}

#[derive(Debug)]
pub enum MirrorError {
    InvalidPath(&'static str),
    Io(io::Error),
    Sqlite(rusqlite::Error),
    NotAMirror,
    UnsupportedVersion(i64),
    ProjectMismatch,
    OwnerActive,
    OwnershipLost,
    RequestActive,
    BootstrapRequired,
    InvalidPage(&'static str),
    RevisionConflict(ItemId),
    Corrupt(&'static str),
    Randomness(getrandom::Error),
}

impl fmt::Display for MirrorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(reason) => write!(formatter, "invalid mirror path: {reason}"),
            Self::Io(error) => write!(formatter, "mirror file error: {error}"),
            Self::Sqlite(error) => write!(formatter, "SQLite mirror error: {error}"),
            Self::NotAMirror => formatter.write_str("file is not a BIF mirror"),
            Self::UnsupportedVersion(version) => {
                write!(formatter, "unsupported mirror schema version {version}")
            }
            Self::ProjectMismatch => formatter.write_str("mirror belongs to a different project"),
            Self::OwnerActive => formatter.write_str("mirror is owned by another writer"),
            Self::OwnershipLost => formatter.write_str("mirror ownership was lost"),
            Self::RequestActive => formatter.write_str("a mirror source request is already active"),
            Self::BootstrapRequired => formatter.write_str("mirror requires a new bootstrap"),
            Self::InvalidPage(reason) => write!(formatter, "invalid source page: {reason}"),
            Self::RevisionConflict(id) => {
                write!(formatter, "conflicting content for {id} at one revision")
            }
            Self::Corrupt(reason) => write!(formatter, "mirror is corrupt: {reason}"),
            Self::Randomness(error) => {
                write!(formatter, "could not generate a mirror identity: {error}")
            }
        }
    }
}

impl Error for MirrorError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for MirrorError {
    fn from(error: rusqlite::Error) -> Self {
        match error {
            rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::IntegralValueOutOfRange(..)
            | rusqlite::Error::InvalidColumnType(..) => Self::Corrupt("undecodable stored value"),
            error => match error.sqlite_error_code() {
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
                    Self::Corrupt("damaged database file")
                }
                _ if is_generic_sqlite_error(&error) => Self::Corrupt("damaged database schema"),
                _ => Self::Sqlite(error),
            },
        }
    }
}

/// Whether this is SQLite's generic error, such as "no such table". All mirror SQL
/// is fixed, so on a supported version only a damaged schema causes it.
fn is_generic_sqlite_error(error: &rusqlite::Error) -> bool {
    match error {
        // rusqlite uses the second form when SQLite reports a position in the SQL,
        // as for "no such column".
        rusqlite::Error::SqliteFailure(error, _) | rusqlite::Error::SqlInputError { error, .. } => {
            // The low byte of an extended code is its primary code.
            error.extended_code & 0xff == rusqlite::ffi::SQLITE_ERROR
        }
        _ => false,
    }
}

/// A failed [`MirrorWriter::step`].
#[derive(Debug)]
pub enum StepError<E> {
    Mirror(MirrorError),
    Source(E),
}

impl<E: fmt::Display> fmt::Display for StepError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mirror(error) => error.fmt(formatter),
            Self::Source(error) => write!(formatter, "sync source error: {error}"),
        }
    }
}

impl<E: Error + 'static> Error for StepError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Mirror(error) => Some(error),
            Self::Source(error) => Some(error),
        }
    }
}
