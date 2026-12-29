//! Standalone durable client mirror of one project's item summaries.
//!
//! The mirror consumes typed scan and poll pages from a [`SyncSource`] and
//! persists them in its own SQLite file, separate from any task ledger.

use std::{error::Error, fmt, io, path::Path};

use rusqlite::Connection;

use crate::{
    application::{ItemSummary, PageSize},
    domain::{ItemId, ProjectId, Revision},
    limits::MAX_CURSOR_BYTES,
};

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
    connection: Connection,
    project: ProjectId,
}

impl MirrorWriter {
    pub fn open(path: impl AsRef<Path>, project: &ProjectId) -> Result<Self, MirrorError> {
        todo!()
    }

    /// Replaces any staged baseline with a fresh one, keeping the published one.
    pub fn begin_bootstrap(&mut self) -> Result<(), MirrorError> {
        todo!()
    }

    pub fn begin_request(&mut self, limit: PageSize) -> Result<PendingRequest, MirrorError> {
        todo!()
    }

    pub fn accept(
        &mut self,
        pending: &PendingRequest,
        page: SourcePage,
    ) -> Result<Acceptance, MirrorError> {
        todo!()
    }

    /// Returns false when the request was stale and nothing changed.
    pub fn abandon(&mut self, pending: &PendingRequest) -> Result<bool, MirrorError> {
        todo!()
    }

    /// Performs one request against `source` and accepts its response.
    pub fn step<S: SyncSource>(
        &mut self,
        source: &mut S,
        limit: PageSize,
    ) -> Result<Acceptance, StepError<S::Error>> {
        todo!()
    }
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
    pub fn open(path: impl AsRef<Path>, project: &ProjectId) -> Result<Self, MirrorError> {
        todo!()
    }

    /// Reads the published baseline in one read transaction.
    pub fn read(&self) -> Result<Baseline, MirrorError> {
        todo!()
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
