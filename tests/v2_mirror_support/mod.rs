//! Typed pages, fixture parsing, and raw inspection shared by the mirror suites.
use std::path::{Path, PathBuf};

use bif::{
    application::{ItemSummary, PageSize},
    domain::{AssigneeId, ItemId, Priority, ProjectId, RequesterId, Revision, Status},
    mirror::{
        Acceptance, Baseline, MirrorError, MirrorReader, MirrorWriter, OpaqueToken, PendingRequest,
        PollPage, Replacement, ScanPage, SourcePage, SourceRequest,
    },
};
use rusqlite::{Connection, types::Value as SqlValue};
use serde_json::Value;

pub const A: &str = "ALICE:bif:001";
pub const B: &str = "ALICE:bif:002";
pub const C: &str = "ALICE:bif:003";
pub const D: &str = "ALICE:bif:004";
pub const E: &str = "ALICE:bif:005";

pub struct MirrorFile {
    pub directory: tempfile::TempDir,
    pub path: PathBuf,
}

impl MirrorFile {
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mirror.sqlite");
        Self { directory, path }
    }

    pub fn writer(&self) -> MirrorWriter {
        MirrorWriter::open(&self.path, &project()).unwrap()
    }

    pub fn read(&self) -> Baseline {
        read(&self.path).unwrap()
    }
}

pub fn project() -> ProjectId {
    ProjectId::new("bif").unwrap()
}

pub fn token(value: &str) -> OpaqueToken {
    OpaqueToken::new(value).unwrap()
}

pub fn limit(value: usize) -> PageSize {
    PageSize::new(value).unwrap()
}

pub fn id(value: &str) -> ItemId {
    let parts: Vec<&str> = value.split(':').collect();
    let [requester, project, sequence] = parts[..] else {
        panic!("invalid item id {value}")
    };
    ItemId::new(
        RequesterId::new(requester).unwrap(),
        ProjectId::new(project).unwrap(),
        sequence.parse().unwrap(),
    )
    .unwrap()
}

pub fn summary(
    item: &str,
    title: &str,
    status: &str,
    priority: Option<&str>,
    assignee: Option<&str>,
    revision: u64,
) -> ItemSummary {
    ItemSummary::new(
        id(item),
        title,
        match status {
            "proposed" => Status::Proposed,
            "ready" => Status::Ready,
            "in_progress" => Status::InProgress,
            "blocked" => Status::Blocked,
            "done" => Status::Done,
            "rejected" => Status::Rejected,
            other => panic!("unknown status {other}"),
        },
        priority.map(|priority| match priority {
            "P0" => Priority::P0,
            "P1" => Priority::P1,
            "P2" => Priority::P2,
            "P3" => Priority::P3,
            "P4" => Priority::P4,
            other => panic!("unknown priority {other}"),
        }),
        assignee.map(|assignee| AssigneeId::new(assignee).unwrap()),
        Revision::new(revision).unwrap(),
    )
}

/// A ready item with every nullable field set.
pub fn item(item: &str, title: &str, revision: u64) -> ItemSummary {
    summary(item, title, "ready", Some("P1"), Some("alice"), revision)
}

pub fn upsert(id: &str, title: &str, revision: u64) -> Replacement {
    Replacement::Upsert(item(id, title, revision))
}

pub fn tombstone(item: &str, revision: u64) -> Replacement {
    Replacement::Tombstone {
        id: id(item),
        revision: Revision::new(revision).unwrap(),
    }
}

pub fn parse_summary(value: &Value) -> ItemSummary {
    summary(
        value["id"].as_str().unwrap(),
        value["title"].as_str().unwrap(),
        value["status"].as_str().unwrap(),
        value["priority"].as_str(),
        value["assignee"].as_str(),
        value["revision"].as_u64().unwrap(),
    )
}

pub fn parse_summaries(value: &Value) -> Vec<ItemSummary> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(parse_summary)
        .collect()
}

pub fn parse_replacements(value: &Value) -> Vec<Replacement> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|replacement| match replacement["kind"].as_str().unwrap() {
            "upsert" => Replacement::Upsert(parse_summary(&replacement["item"])),
            "tombstone" => tombstone(
                replacement["item_id"].as_str().unwrap(),
                replacement["revision"].as_u64().unwrap(),
            ),
            other => panic!("unknown replacement {other}"),
        })
        .collect()
}

pub fn parse_scan(envelope: &Value) -> ScanPage {
    let result = &envelope["result"];
    ScanPage {
        schema_version: envelope["schema_version"].as_u64().unwrap() as u32,
        items: parse_summaries(&result["items"]),
        next_cursor: result["next_cursor"].as_str().map(token),
        sync_start_cursor: token(result["sync_start_cursor"].as_str().unwrap()),
    }
}

pub fn scan(items: Vec<ItemSummary>, next: Option<&str>, start: &str) -> ScanPage {
    ScanPage {
        schema_version: 1,
        items,
        next_cursor: next.map(token),
        sync_start_cursor: token(start),
    }
}

/// A complete one-page poll.
pub fn poll(source: &str, next: &str, replacements: Vec<Replacement>) -> PollPage {
    window(source, next, 1, 1, replacements)
}

pub fn window(
    source: &str,
    next: &str,
    through: i64,
    high_water: i64,
    replacements: Vec<Replacement>,
) -> PollPage {
    PollPage {
        schema_version: 1,
        source_checkpoint: token(source),
        high_water,
        through,
        complete: through == high_water,
        replacements,
        next_cursor: token(next),
    }
}

pub fn expect_scan(pending: &PendingRequest, cursor: Option<&str>) {
    assert_eq!(
        pending.request(),
        &SourceRequest::Scan {
            cursor: cursor.map(token)
        }
    );
}

pub fn expect_poll(pending: &PendingRequest, checkpoint: &str) {
    assert_eq!(
        pending.request(),
        &SourceRequest::Poll {
            checkpoint: token(checkpoint)
        }
    );
}

pub fn deliver_scan(writer: &mut MirrorWriter, page: ScanPage) -> Result<Acceptance, MirrorError> {
    let pending = writer.begin_request(limit(100)).unwrap();
    writer.accept(&pending, SourcePage::Scan(page))
}

pub fn deliver_poll(writer: &mut MirrorWriter, page: PollPage) -> Result<Acceptance, MirrorError> {
    let pending = writer.begin_request(limit(100)).unwrap();
    writer.accept(&pending, SourcePage::Poll(page))
}

/// Publish exactly `items` at `checkpoint`, through a scan and an empty replay.
pub fn bootstrap(writer: &mut MirrorWriter, items: Vec<ItemSummary>, checkpoint: &str) {
    let start = format!("start-of-{checkpoint}");
    writer.begin_bootstrap().unwrap();
    assert_eq!(
        deliver_scan(writer, scan(items, None, &start)).unwrap(),
        Acceptance::Advanced
    );
    assert_eq!(
        deliver_poll(writer, poll(&start, checkpoint, vec![])).unwrap(),
        Acceptance::Published
    );
}

/// The published baseline in identity order; the contract promises no other order.
pub fn read(path: &Path) -> Result<Baseline, MirrorError> {
    let mut baseline = MirrorReader::open(path, &project())?.read()?;
    baseline.items.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(baseline)
}

/// Every persisted mirror row, including tombstones, staging and the attempt.
pub fn dump(path: &Path) -> Vec<Vec<SqlValue>> {
    let connection = Connection::open(path).unwrap();
    let mut rows = vec![];
    for sql in [
        "SELECT * FROM mirror_state",
        "SELECT * FROM baselines ORDER BY slot",
        "SELECT * FROM records ORDER BY baseline_id, requester, sequence",
    ] {
        let mut statement = connection.prepare(sql).unwrap();
        let columns = statement.column_count();
        rows.extend(
            statement
                .query_map([], |row| (0..columns).map(|index| row.get(index)).collect())
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap(),
        );
    }
    rows
}

pub fn execute(path: &Path, sql: &str) {
    Connection::open(path).unwrap().execute_batch(sql).unwrap();
}
