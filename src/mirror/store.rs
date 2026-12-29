//! The mirror's SQLite schema, file identity and row encoding.

use std::{fmt::Write as _, fs::File, os::unix::ffi::OsStrExt, path::Path, time::Duration};

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row, params};

use super::{
    MIRROR_APPLICATION_ID, MIRROR_SCHEMA_VERSION, MirrorError, OpaqueToken, Replacement,
    SourceRequest, ownership::MirrorPath,
};
use crate::{
    application::ItemSummary,
    domain::{AssigneeId, ItemId, ProjectId, RequesterId, Revision},
    storage::{self, journal::random_identity},
};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// `record_count` includes tombstones, so losing any row is detectable.
const SCHEMA: &str = "
CREATE TABLE mirror_state (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  project_id TEXT NOT NULL CHECK (length(project_id) > 0),
  attempt_id TEXT
) STRICT;
CREATE TABLE baselines (
  slot TEXT PRIMARY KEY CHECK (slot IN ('published', 'staging')),
  baseline_id TEXT NOT NULL UNIQUE CHECK (length(baseline_id) = 32),
  phase TEXT NOT NULL CHECK (phase IN ('scanning', 'catching_up', 'complete')),
  start_checkpoint TEXT,
  cursor TEXT,
  window_through INTEGER,
  window_high_water INTEGER,
  record_count INTEGER NOT NULL CHECK (record_count >= 0),
  CHECK ((window_through IS NULL) = (window_high_water IS NULL)),
  CHECK (phase = 'scanning' OR cursor IS NOT NULL)
) STRICT;
CREATE TABLE records (
  baseline_id TEXT NOT NULL REFERENCES baselines (baseline_id) ON DELETE CASCADE,
  requester TEXT NOT NULL,
  sequence INTEGER NOT NULL CHECK (sequence > 0),
  revision INTEGER NOT NULL CHECK (revision > 0),
  deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
  title TEXT,
  status TEXT,
  priority TEXT,
  assignee TEXT,
  PRIMARY KEY (baseline_id, requester, sequence),
  CHECK ((deleted = 0 AND title IS NOT NULL AND status IS NOT NULL) OR
         (deleted = 1 AND title IS NULL AND status IS NULL
          AND priority IS NULL AND assignee IS NULL))
) STRICT;
";

fn open_file(path: &Path, access: OpenFlags) -> Result<Connection, MirrorError> {
    let flags = access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    Ok(Connection::open_with_flags(path, flags)?)
}

/// Refuses a foreign file without locking it, recovering its WAL or creating
/// sidecars beside it.
pub(super) fn check_application(path: &Path) -> Result<(), MirrorError> {
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            write!(uri, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    uri.push_str("?immutable=1");
    let connection = open_file(
        Path::new(&uri),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    // An interrupted checkpoint can leave the file shorter than its header says.
    // This setting makes SQLite read that header instead of rejecting the file.
    connection.pragma_update(None, "writable_schema", "ON")?;
    require_application_id(&connection)
}

fn require_application_id(connection: &Connection) -> Result<(), MirrorError> {
    match connection.pragma_query_value(None, "application_id", |row| row.get::<_, i32>(0)) {
        Ok(MIRROR_APPLICATION_ID) => Ok(()),
        Ok(_) => Err(MirrorError::NotAMirror),
        Err(error) if error.sqlite_error_code() == Some(ErrorCode::NotADatabase) => {
            Err(MirrorError::NotAMirror)
        }
        Err(error) => Err(error.into()),
    }
}

/// Creates the mirror under a temporary name, so its path is either absent or a
/// complete mirror.
pub(super) fn create(path: &MirrorPath, project: &ProjectId) -> Result<(), MirrorError> {
    let temporary = tempfile::Builder::new()
        .prefix(".bif-mirror-")
        .tempfile_in(path.parent())
        .map_err(MirrorError::Io)?;
    let mut connection = open_file(temporary.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let transaction = connection.transaction()?;
    transaction.pragma_update(None, "application_id", MIRROR_APPLICATION_ID)?;
    transaction.pragma_update(None, "user_version", MIRROR_SCHEMA_VERSION)?;
    transaction.execute_batch(SCHEMA)?;
    transaction.execute(
        "INSERT INTO mirror_state (singleton, project_id) VALUES (1, ?1)",
        [project.as_str()],
    )?;
    transaction.commit()?;
    connection.close().map_err(|(_, error)| error)?;
    temporary.as_file().sync_all().map_err(MirrorError::Io)?;
    // Close our descriptor before the file is reachable under its final name.
    temporary
        .into_temp_path()
        .persist_noclobber(path.database())
        .map_err(|error| MirrorError::Io(error.error))?;
    File::open(path.parent())
        .and_then(|directory| directory.sync_all())
        .map_err(MirrorError::Io)
}

pub(super) fn open_writer(path: &Path, project: &ProjectId) -> Result<Connection, MirrorError> {
    let connection = open_mirror(path, project, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    Ok(connection)
}

pub(super) fn open_reader(path: &Path, project: &ProjectId) -> Result<Connection, MirrorError> {
    open_mirror(path, project, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

fn open_mirror(
    path: &Path,
    project: &ProjectId,
    access: OpenFlags,
) -> Result<Connection, MirrorError> {
    let connection = open_file(path, access)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    require_application_id(&connection)?;
    let version = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != MIRROR_SCHEMA_VERSION {
        return Err(MirrorError::UnsupportedVersion(version));
    }
    let stored: String = connection
        .query_row("SELECT project_id FROM mirror_state", [], |row| row.get(0))
        .optional()?
        .ok_or(MirrorError::Corrupt("mirror state is missing"))?;
    if stored != project.as_str() {
        return Err(MirrorError::ProjectMismatch);
    }
    Ok(connection)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Slot {
    Published,
    Staging,
}

impl Slot {
    fn as_str(self) -> &'static str {
        match self {
            Self::Published => "published",
            Self::Staging => "staging",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Phase {
    Scanning,
    CatchingUp,
    Complete,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Scanning => "scanning",
            Self::CatchingUp => "catching_up",
            Self::Complete => "complete",
        }
    }

    fn parse(value: &str) -> Result<Self, MirrorError> {
        [Self::Scanning, Self::CatchingUp, Self::Complete]
            .into_iter()
            .find(|phase| phase.as_str() == value)
            .ok_or(MirrorError::Corrupt("unknown baseline phase"))
    }
}

/// The unfinished poll a continuation must extend.
#[derive(Clone, Copy, Debug)]
pub(super) struct Window {
    pub through: i64,
    pub high_water: i64,
}

/// One row of `baselines`.
#[derive(Debug)]
pub(super) struct StoredBaseline {
    pub slot: Slot,
    pub id: String,
    pub phase: Phase,
    /// Learned from the first scan page.
    pub start: Option<OpaqueToken>,
    /// The next request's token; absent only before the first scan page.
    pub cursor: Option<OpaqueToken>,
    pub window: Option<Window>,
    pub record_count: i64,
}

impl StoredBaseline {
    pub fn load(connection: &Connection, slot: Slot) -> Result<Option<Self>, MirrorError> {
        let mut statement = connection.prepare_cached(
            "SELECT baseline_id, phase, start_checkpoint, cursor,
                    window_through, window_high_water, record_count
             FROM baselines WHERE slot = ?1",
        )?;
        let mut rows = statement.query([slot.as_str()])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let window = match (row.get(4)?, row.get(5)?) {
            (Some(through), Some(high_water)) => Some(Window {
                through,
                high_water,
            }),
            (None, None) => None,
            _ => return Err(MirrorError::Corrupt("incomplete poll window")),
        };
        Ok(Some(Self {
            slot,
            id: row.get(0)?,
            phase: Phase::parse(&row.get::<_, String>(1)?)?,
            start: token(row.get(2)?)?,
            cursor: token(row.get(3)?)?,
            window,
            record_count: row.get(6)?,
        }))
    }

    pub fn checkpoint(&self) -> Result<OpaqueToken, MirrorError> {
        self.cursor
            .clone()
            .ok_or(MirrorError::Corrupt("baseline has no checkpoint"))
    }

    pub fn request(&self) -> Result<SourceRequest, MirrorError> {
        Ok(match self.phase {
            Phase::Scanning => SourceRequest::Scan {
                cursor: self.cursor.clone(),
            },
            Phase::CatchingUp | Phase::Complete => SourceRequest::Poll {
                checkpoint: self.checkpoint()?,
            },
        })
    }

    /// Fails unless this baseline can be served or advanced.
    pub fn require_intact(&self, connection: &Connection) -> Result<(), MirrorError> {
        match (self.slot, self.phase) {
            (Slot::Published, Phase::Complete)
            | (Slot::Staging, Phase::Scanning | Phase::CatchingUp) => {}
            (Slot::Published, _) => return Err(MirrorError::BootstrapRequired),
            (Slot::Staging, Phase::Complete) => {
                return Err(MirrorError::Corrupt("staged baseline is already complete"));
            }
        }
        let actual: i64 = connection
            .prepare_cached("SELECT count(*) FROM records WHERE baseline_id = ?1")?
            .query_row([&self.id], |row| row.get(0))?;
        if actual != self.record_count {
            return Err(MirrorError::BootstrapRequired);
        }
        Ok(())
    }

    /// Persists every field of the row that is identified by `id`.
    pub fn save(&self, connection: &Connection) -> Result<(), MirrorError> {
        connection
            .prepare_cached(
                "UPDATE baselines
                 SET slot = ?2, phase = ?3, start_checkpoint = ?4, cursor = ?5,
                     window_through = ?6, window_high_water = ?7, record_count = ?8
                 WHERE baseline_id = ?1",
            )?
            .execute(params![
                self.id,
                self.slot.as_str(),
                self.phase.as_str(),
                self.start.as_ref().map(OpaqueToken::as_str),
                self.cursor.as_ref().map(OpaqueToken::as_str),
                self.window.map(|window| window.through),
                self.window.map(|window| window.high_water),
                self.record_count,
            ])?;
        Ok(())
    }

    pub fn greatest_id(
        &self,
        connection: &Connection,
        project: &ProjectId,
    ) -> Result<Option<ItemId>, MirrorError> {
        let mut statement = connection.prepare_cached(
            "SELECT requester, sequence FROM records WHERE baseline_id = ?1
             ORDER BY requester DESC, sequence DESC LIMIT 1",
        )?;
        let mut rows = statement.query([&self.id])?;
        rows.next()?.map(|row| item_id(row, project)).transpose()
    }

    /// Applies the revision rule, counting an item seen for the first time.
    pub fn apply(
        &mut self,
        connection: &Connection,
        replacement: &Replacement,
    ) -> Result<(), MirrorError> {
        let id = replacement.id();
        match self.record(connection, id)? {
            None => self.record_count += 1,
            Some(stored) if replacement.revision() > stored.revision() => {}
            Some(stored) if replacement.revision() < stored.revision() => return Ok(()),
            Some(stored) if stored == *replacement => return Ok(()),
            Some(_) => return Err(MirrorError::RevisionConflict(id.clone())),
        }
        let live = match replacement {
            Replacement::Upsert(item) => Some(item),
            Replacement::Tombstone { .. } => None,
        };
        connection
            .prepare_cached(
                "INSERT OR REPLACE INTO records
                 (baseline_id, requester, sequence, revision, deleted,
                  title, status, priority, assignee)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(params![
                self.id,
                id.requester().as_str(),
                signed(id.sequence())?,
                signed(replacement.revision().get())?,
                live.is_none(),
                live.map(|item| &item.title),
                live.map(|item| storage::status(item.status)),
                live.and_then(|item| item.priority).map(storage::priority),
                live.and_then(|item| item.assignee.as_ref())
                    .map(AssigneeId::as_str),
            ])?;
        Ok(())
    }

    fn record(
        &self,
        connection: &Connection,
        id: &ItemId,
    ) -> Result<Option<Replacement>, MirrorError> {
        let mut statement = connection.prepare_cached(
            "SELECT requester, sequence, revision, deleted, title, status, priority, assignee
             FROM records WHERE baseline_id = ?1 AND requester = ?2 AND sequence = ?3",
        )?;
        let mut rows = statement.query(params![
            self.id,
            id.requester().as_str(),
            signed(id.sequence())?
        ])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let deleted: bool = row.get(3)?;
        Ok(Some(if deleted {
            Replacement::Tombstone {
                id: item_id(row, id.project())?,
                revision: revision(row)?,
            }
        } else {
            Replacement::Upsert(summary(row, id.project())?)
        }))
    }

    /// Live items in identity order.
    pub fn items(
        &self,
        connection: &Connection,
        project: &ProjectId,
    ) -> Result<Vec<ItemSummary>, MirrorError> {
        let mut statement = connection.prepare_cached(
            "SELECT requester, sequence, revision, deleted, title, status, priority, assignee
             FROM records WHERE baseline_id = ?1 AND deleted = 0
             ORDER BY requester, sequence",
        )?;
        let mut rows = statement.query([&self.id])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            items.push(summary(row, project)?);
        }
        Ok(items)
    }
}

/// Replaces any staged baseline with an empty one under a fresh identity.
pub(super) fn restart_staging(connection: &Connection) -> Result<(), MirrorError> {
    delete_slot(connection, Slot::Staging)?;
    let id = random_identity().map_err(MirrorError::Randomness)?;
    connection.execute(
        "INSERT INTO baselines (slot, baseline_id, phase, record_count) VALUES (?1, ?2, ?3, 0)",
        [Slot::Staging.as_str(), &id, Phase::Scanning.as_str()],
    )?;
    Ok(())
}

/// Removes a slot's baseline together with its records.
pub(super) fn delete_slot(connection: &Connection, slot: Slot) -> Result<(), MirrorError> {
    connection.execute("DELETE FROM baselines WHERE slot = ?1", [slot.as_str()])?;
    Ok(())
}

pub(super) fn load_attempt(connection: &Connection) -> Result<Option<String>, MirrorError> {
    connection
        .query_row("SELECT attempt_id FROM mirror_state", [], |row| row.get(0))
        .optional()?
        .ok_or(MirrorError::Corrupt("mirror state is missing"))
}

pub(super) fn save_attempt(
    connection: &Connection,
    attempt: Option<&str>,
) -> Result<(), MirrorError> {
    connection.execute("UPDATE mirror_state SET attempt_id = ?1", [attempt])?;
    Ok(())
}

fn token(value: Option<String>) -> Result<Option<OpaqueToken>, MirrorError> {
    value
        .map(OpaqueToken::new)
        .transpose()
        .map_err(|_| MirrorError::Corrupt("invalid stored token"))
}

fn signed(value: u64) -> Result<i64, MirrorError> {
    i64::try_from(value).map_err(|_| MirrorError::InvalidPage("item number is out of range"))
}

fn unsigned(value: i64) -> Result<u64, MirrorError> {
    u64::try_from(value).map_err(|_| MirrorError::Corrupt("negative stored number"))
}

/// Decodes the leading `requester, sequence` columns.
fn item_id(row: &Row<'_>, project: &ProjectId) -> Result<ItemId, MirrorError> {
    let stored: String = row.get(0)?;
    let requester = RequesterId::new(&stored)
        .ok()
        .filter(|requester| requester.as_str() == stored)
        .ok_or(MirrorError::Corrupt("invalid stored requester"))?;
    ItemId::new(requester, project.clone(), unsigned(row.get(1)?)?)
        .map_err(|_| MirrorError::Corrupt("invalid stored sequence"))
}

fn revision(row: &Row<'_>) -> Result<Revision, MirrorError> {
    Revision::new(unsigned(row.get(2)?)?)
        .map_err(|_| MirrorError::Corrupt("invalid stored revision"))
}

fn summary(row: &Row<'_>, project: &ProjectId) -> Result<ItemSummary, MirrorError> {
    let title: String = row.get(4)?;
    if title.is_empty() {
        return Err(MirrorError::Corrupt("invalid stored title"));
    }
    let status = storage::parse_status(&row.get::<_, String>(5)?, "")
        .map_err(|_| MirrorError::Corrupt("invalid stored status"))?;
    let priority = row
        .get::<_, Option<String>>(6)?
        .map(|value| storage::parse_priority(&value, ""))
        .transpose()
        .map_err(|_| MirrorError::Corrupt("invalid stored priority"))?;
    let assignee = row
        .get::<_, Option<String>>(7)?
        .map(|stored| {
            AssigneeId::new(&stored)
                .ok()
                .filter(|assignee| assignee.as_str() == stored)
                .ok_or(MirrorError::Corrupt("invalid stored assignee"))
        })
        .transpose()?;
    Ok(ItemSummary::new(
        item_id(row, project)?,
        title,
        status,
        priority,
        assignee,
        revision(row)?,
    ))
}
