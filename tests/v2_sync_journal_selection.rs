#[allow(dead_code)]
mod maintenance_support;

use bif::{
    application::{
        Actor, ActorKind, AuthorizationRequest, Command, Execution, ObservedExecution, PageSize,
        SyncCursorContext,
    },
    domain::ProjectId,
    storage::{
        self,
        journal::{
            JOURNAL_RANGE_SQL, JournalSnapshot, SelectedJournalWindow, SyncCursorError, SyncWindow,
            select_sync_window,
        },
        maintenance,
    },
};
use maintenance_support::{Fixture, capture};
use rusqlite::{
    Connection, StatementStatus, params,
    trace::{TraceEvent, TraceEventCodes},
};
use std::cell::Cell;

fn authorization() -> AuthorizationRequest<'static> {
    AuthorizationRequest {
        actor: Actor {
            kind: ActorKind::Human,
            id: "ALICE",
            surface: "test",
            host: "local",
        },
        execution: Execution::Direct {
            surface: "test",
            host: "local",
        },
        observed_execution: ObservedExecution::Direct,
        command: Command::Read,
        human_authorization: None,
    }
}

fn token(db: &Connection, project: &ProjectId, c: i64, h: Option<i64>) -> String {
    let snapshot = JournalSnapshot::begin(db).unwrap();
    let context = SyncCursorContext::new(
        snapshot.store_id(),
        snapshot.metadata().generation.as_str(),
        project,
    );
    let token = match h {
        Some(h) => context.continuation(c, h),
        None => context.checkpoint(c),
    }
    .unwrap();
    snapshot.finish().unwrap();
    token
}

fn select(
    db: &Connection,
    project: &ProjectId,
    cursor: &str,
    request: usize,
    journal: usize,
) -> SelectedJournalWindow {
    select_sync_window(
        db,
        &authorization(),
        project,
        cursor,
        PageSize::new(request).unwrap(),
        PageSize::new(journal).unwrap(),
    )
    .unwrap()
}

// Two captures A,B followed by noise interleaved with A at 4,6,8 and a long noise tail.
fn sparse() -> (Fixture, Connection) {
    let fixture = Fixture::new();
    let db = storage::open(&fixture.store).unwrap();
    db.execute_batch("INSERT INTO projects VALUES ('noise','time');
 INSERT INTO items (item_id, requester, project_id, sequence, title, status, revision, captured_at, updated_at)
 VALUES ('ALICE:noise:001','ALICE','noise',1,'Title','proposed',1,'time','time');
 WITH RECURSIVE n(x) AS (VALUES(3) UNION ALL SELECT x+1 FROM n WHERE x<10000)
 INSERT INTO operations
 SELECT printf('op-%d',x), CASE WHEN x IN (4,6,8) THEN (SELECT item_id FROM change_journal WHERE change_seq=1)
 ELSE 'ALICE:noise:001' END,'triage',x,x+1,'time' FROM n;
 INSERT INTO change_journal(operation_id,item_id,project_id,item_revision)
 SELECT operation_id,o.item_id,i.project_id,o.item_revision FROM operations o JOIN items i USING(item_id)
 WHERE operation_id LIKE 'op-%' ORDER BY o.item_revision;
 UPDATE items SET revision = (SELECT MAX(item_revision) FROM operations WHERE operations.item_id = items.item_id)
 WHERE item_id IN (SELECT item_id FROM operations WHERE operation_id LIKE 'op-%');").unwrap();
    let generation = JournalSnapshot::begin(&db)
        .unwrap()
        .metadata()
        .generation
        .clone();
    maintenance::activate(&fixture.store, &generation).unwrap();
    (fixture, db)
}

thread_local! {
 static RANGE_RUNS:Cell<usize>=const {Cell::new(0)};
 static ROWS:Cell<usize>=const {Cell::new(0)};
 static STEPS:Cell<i64>=const {Cell::new(0)};
}

fn trace(event: TraceEvent<'_>) {
    match event {
        TraceEvent::Row(stmt) if stmt.sql().contains("FROM change_journal") => {
            ROWS.set(ROWS.get() + 1)
        }
        TraceEvent::Profile(stmt, _) => {
            if stmt.sql() == JOURNAL_RANGE_SQL {
                RANGE_RUNS.set(RANGE_RUNS.get() + 1);
            }
            STEPS.set(STEPS.get() + i64::from(stmt.get_status(StatementStatus::VmStep)))
        }
        _ => {}
    }
}

#[test]
fn limits_apply_before_coalescing_and_only_one_matching_sentinel_is_read() {
    let (_fixture, db) = sparse();
    let project = ProjectId::new("bif").unwrap();
    let cursor = token(&db, &project, 0, None);
    for (request, journal) in [(3, 100), (100, 3), (1, 100)] {
        ROWS.set(0);
        db.trace_v2(TraceEventCodes::all(), Some(trace));
        let page = select(&db, &project, &cursor, request, journal);
        db.trace_v2(TraceEventCodes::empty(), None);
        let n = request.min(journal);
        assert_eq!(ROWS.get(), n + 1);
        assert_eq!(
            page.window,
            SyncWindow {
                covered_through: 0,
                high_water: 10000
            }
        );
        assert!(!page.complete);
        assert_eq!(
            page.consumed
                .iter()
                .map(|c| c.change_seq)
                .collect::<Vec<_>>(),
            [1, 2, 4][..n]
        );
        assert_eq!(page.through, [1, 2, 4][n - 1]);
        if n == 1 {
            assert_eq!(page.coalesced, page.consumed);
        } else {
            assert_eq!(
                page.coalesced,
                [page.consumed[2].clone(), page.consumed[1].clone()]
            );
        }
    }
    let exact = select(&db, &project, &token(&db, &project, 4, Some(10000)), 2, 2);
    assert_eq!((exact.complete, exact.through), (true, 10000));
    assert_eq!(
        exact
            .consumed
            .iter()
            .map(|c| c.change_seq)
            .collect::<Vec<_>>(),
        [6, 8]
    );
    assert_eq!(exact.coalesced, [exact.consumed[1].clone()]);
}

#[test]
fn full_noise_page_reads_a_sentinel_only_when_more_changes_exist() {
    let (_fixture, db) = sparse();
    let project = ProjectId::new("noise").unwrap();
    for (c, rows, through, complete) in [(8, 101, 108, false), (9900, 100, 10000, true)] {
        let cursor = token(&db, &project, c, None);
        ROWS.set(0);
        db.trace_v2(TraceEventCodes::all(), Some(trace));
        let page = select(&db, &project, &cursor, 100, 100);
        db.trace_v2(TraceEventCodes::empty(), None);
        assert_eq!(ROWS.get(), rows);
        assert!(
            page.consumed
                .iter()
                .map(|change| change.change_seq)
                .eq(c + 1..=through)
        );
        assert_eq!((page.through, page.complete), (through, complete));
    }
}

#[test]
fn unrelated_tail_and_empty_window_complete_without_scanning_history() {
    let (_fixture, db) = sparse();
    let project = ProjectId::new("bif").unwrap();
    let plan = db
        .prepare(&format!("EXPLAIN QUERY PLAN {JOURNAL_RANGE_SQL}"))
        .unwrap()
        .query_map(params!["bif", 8, 10000, 2], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|s| s.contains("SEARCH") && s.contains("idx_change_journal_project_seq")),
        "{plan:?}"
    );
    println!("range plan={plan:?}");
    for c in [8, 10000] {
        RANGE_RUNS.set(0);
        ROWS.set(0);
        let cursor = token(&db, &project, c, None);
        // Cached statements retain cumulative SQLite status counters.
        db.flush_prepared_statement_cache();
        STEPS.set(0);
        db.trace_v2(TraceEventCodes::all(), Some(trace));
        let page = select(&db, &project, &cursor, 1, 1);
        db.trace_v2(TraceEventCodes::empty(), None);
        assert_eq!((page.complete, page.through), (true, 10000));
        assert!(page.consumed.is_empty() && page.coalesced.is_empty());
        assert_eq!(ROWS.get(), 0);
        assert_eq!(RANGE_RUNS.get(), usize::from(c < 10000));
        println!(
            "C={c} range runs={} selector VM steps={}",
            RANGE_RUNS.get(),
            STEPS.get()
        );
        assert!((1..1000).contains(&STEPS.get()));
    }
}

#[test]
fn outer_wal_snapshot_and_continuation_each_hold_high_water() {
    let fixture = Fixture::new();
    let db = storage::open(&fixture.store).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    let generation = JournalSnapshot::begin(&db)
        .unwrap()
        .metadata()
        .generation
        .clone();
    drop(db);
    maintenance::activate(&fixture.store, &generation).unwrap();
    let mut db = storage::open(&fixture.store).unwrap();
    let mut writer = storage::open(&fixture.store).unwrap();
    let project = ProjectId::new("bif").unwrap();
    let checkpoint = token(&db, &project, 1, None);
    let continuation = token(&db, &project, 1, Some(2));
    let tx = db.transaction().unwrap();
    tx.query_row("SELECT high_water FROM journal_metadata", [], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap();
    capture(&mut writer, "three", "third");
    let pinned = select(&tx, &project, &checkpoint, 10, 10);
    tx.commit().unwrap();
    let fixed = select(&db, &project, &continuation, 10, 10);
    for page in [pinned, fixed] {
        assert_eq!(
            (page.window.high_water, page.through, page.complete),
            (2, 2, true)
        );
        assert_eq!(page.consumed.len(), 1);
        assert_eq!(page.consumed[0].change_seq, 2);
    }
    assert_eq!(select(&db, &project, &checkpoint, 10, 10).through, 3);
}

#[test]
fn denied_before_decoding_or_storage() {
    let mut denied = authorization();
    denied.observed_execution = ObservedExecution::Agent {
        agent_id: "untrusted",
    };
    let limit = PageSize::new(1).unwrap();
    assert!(matches!(
        select_sync_window(
            &Connection::open_in_memory().unwrap(),
            &denied,
            &ProjectId::new("bif").unwrap(),
            "garbage",
            limit,
            limit
        ),
        Err(SyncCursorError::Unauthorized)
    ));
}

#[test]
fn disabled_store_rejects_a_valid_checkpoint() {
    let fixture = Fixture::new();
    let db = storage::open(&fixture.store).unwrap();
    let project = ProjectId::new("bif").unwrap();
    let cursor = token(&db, &project, 0, None);
    let limit = PageSize::new(1).unwrap();
    assert!(matches!(
        select_sync_window(&db, &authorization(), &project, &cursor, limit, limit),
        Err(SyncCursorError::SyncDisabled)
    ));
}
