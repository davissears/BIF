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
        journal::{JournalError, JournalSnapshot, SyncCursorError, hydrate_sync_window},
        maintenance,
    },
};
use maintenance_support::Fixture;
use rusqlite::{
    Connection, params,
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

use bif::{
    mcp::TOOL_RESPONSE_BUDGET_BYTES,
    v2_response::{
        EncodeError, MAXIMUM_RESPONSE_BYTES, ReadError, RecordKind, ResponseBudget, write_sync_poll,
    },
};
use serde_json::{Value, json};

const A: &str = "ALICE:bif:001";
const B: &str = "ALICE:bif:002";

fn store() -> (Fixture, Connection, ProjectId) {
    let fixture = Fixture::new();
    let db = storage::open(&fixture.store).unwrap();
    let generation = JournalSnapshot::begin(&db)
        .unwrap()
        .metadata()
        .generation
        .clone();
    maintenance::activate(&fixture.store, &generation).unwrap();
    (fixture, db, ProjectId::new("bif").unwrap())
}

// Append revision-only changes after the two fixture captures.
fn revise(db: &Connection, id: &str) {
    let tx = db.unchecked_transaction().unwrap();
    assert_eq!(
        tx.execute("UPDATE items SET revision=revision+1 WHERE item_id=?", [id])
            .unwrap(),
        1
    );
    tx.execute("INSERT INTO operations SELECT item_id||revision,item_id,'triage',revision-1,revision,'now' FROM items WHERE item_id=?",[id]).unwrap();
    tx.execute("INSERT INTO change_journal(operation_id,item_id,project_id,item_revision) SELECT item_id||revision,item_id,project_id,revision FROM items WHERE item_id=?",[id]).unwrap();
    tx.commit().unwrap();
}

fn poll(db: &Connection, p: &ProjectId, c: &str, n: usize, max: usize) -> (Value, usize) {
    let batch = hydrate_sync_window(
        db,
        &authorization(),
        p,
        c,
        PageSize::new(n).unwrap(),
        PageSize::new(100).unwrap(),
    )
    .unwrap();
    assert!(db.is_autocommit());
    let mut out = vec![];
    let stats = write_sync_poll(&mut out, &batch, ResponseBudget::new(max).unwrap()).unwrap();
    let envelope: Value = serde_json::from_slice(&out).unwrap();
    let r = &envelope["result"];
    assert_eq!(
        envelope,
        json!({"api_version":2,"schema_version":1,"ok":true,"result":r})
    );
    assert_eq!(
        stats.json_bytes,
        serde_json::to_vec(&envelope).unwrap().len()
    );
    assert!(stats.json_bytes <= max);
    assert_eq!(
        stats.emitted_records,
        r["replacements"].as_array().unwrap().len()
    );
    assert_eq!(r["source_checkpoint"], c);
    let h = r["high_water"].as_i64().unwrap();
    let through = r["through"].as_i64().unwrap();
    assert_eq!(r["complete"], through == h);
    assert_eq!(
        r["next_cursor"],
        token(db, p, through, (through < h).then_some(h))
    );
    (r.clone(), stats.json_bytes)
}

thread_local! {static LOADS:Cell<usize>=const{Cell::new(0)};}
fn trace(event: TraceEvent<'_>) {
    if let TraceEvent::Profile(stmt, _) = event {
        let sql = stmt.sql().to_ascii_lowercase();
        if sql.split_whitespace().any(|word| word == "items") {
            LOADS.set(LOADS.get() + 1);
        }
    }
}

#[test]
fn one_batch_returns_complete_current_upserts_and_explicit_clears() {
    let (_fixture, db, p) = store();
    db.execute_batch("UPDATE items SET priority='P1',assignee='alice' WHERE sequence=1")
        .unwrap();
    revise(&db, A);
    let c = token(&db, &p, 3, None);
    db.execute_batch(
        "UPDATE items SET priority=NULL,assignee=NULL,status='rejected' WHERE sequence=1",
    )
    .unwrap();
    for id in [A, A, B] {
        revise(&db, id);
    }
    LOADS.set(0);
    db.trace_v2(TraceEventCodes::all(), Some(trace));
    let (r, _) = poll(&db, &p, &c, 100, MAXIMUM_RESPONSE_BYTES);
    db.trace_v2(TraceEventCodes::empty(), None);
    assert_eq!(LOADS.get(), 1);
    assert_eq!(r["through"], 6);
    assert_eq!(r["high_water"], 6);
    assert_eq!(
        r["replacements"],
        json!([
 {"kind":"upsert","item":{"id":A,"title":"original","priority":null,"assignee":null,"status":"rejected","revision":4}},
 {"kind":"upsert","item":{"id":B,"title":"second","priority":null,"assignee":null,"status":"proposed","revision":2}}])
    );
}

#[test]
fn fixed_water_allows_newer_state_and_batch_survives_snapshot_release() {
    let (_fixture, db, p) = store();
    let c = token(&db, &p, 0, None);
    let (first, _) = poll(&db, &p, &c, 1, MAXIMUM_RESPONSE_BYTES);
    assert_eq!(first["through"], 1);
    assert_eq!(first["high_water"], 2);
    revise(&db, B);
    let next = first["next_cursor"].as_str().unwrap();
    let limit = PageSize::new(100).unwrap();
    let batch = hydrate_sync_window(&db, &authorization(), &p, next, limit, limit).unwrap();
    assert!(db.is_autocommit());
    revise(&db, B);
    let mut out = vec![];
    write_sync_poll(&mut out, &batch, ResponseBudget::default()).unwrap();
    let page: Value = serde_json::from_slice(&out).unwrap();
    let r = &page["result"];
    assert_eq!(r["source_checkpoint"], next);
    assert_eq!(r["high_water"], 2);
    assert_eq!(r["through"], 2);
    assert_eq!(r["complete"], true);
    assert_eq!(r["replacements"][0]["item"]["revision"], 2);
    let (later, _) = poll(
        &db,
        &p,
        r["next_cursor"].as_str().unwrap(),
        100,
        MAXIMUM_RESPONSE_BYTES,
    );
    assert_eq!(later["through"], 4);
    assert_eq!(later["replacements"][0]["item"]["revision"], 3);
    let (empty, _) = poll(
        &db,
        &p,
        later["next_cursor"].as_str().unwrap(),
        100,
        MAXIMUM_RESPONSE_BYTES,
    );
    assert_eq!(empty["through"], 4);
    assert_eq!(empty["replacements"], json!([]));
}

fn pad(db: &Connection, id: &str, bytes: usize) {
    let title = "界".repeat(bytes / 3) + &"x".repeat(bytes % 3);
    db.execute(
        "UPDATE items SET title=? WHERE item_id=?",
        params![title, id],
    )
    .unwrap();
}

#[test]
fn shrinking_recomputes_the_consumed_prefix_and_resumes_without_skips() {
    for max in [MAXIMUM_RESPONSE_BYTES, TOOL_RESPONSE_BUDGET_BYTES] {
        for (changes, through) in [([A, A, B], 4), ([A, B, A], 3)] {
            let (_fixture, db, p) = store();
            for id in changes {
                revise(&db, id);
            }
            for id in [A, B] {
                pad(&db, id, max / 2);
            }
            let c = token(&db, &p, 2, None);
            let (r, _) = poll(&db, &p, &c, 100, max);
            assert_eq!(r["high_water"], 5);
            assert_eq!(r["through"], through);
            assert_eq!(r["replacements"].as_array().unwrap().len(), 1);
            assert_eq!(r["replacements"][0]["item"]["id"], A);
            assert_eq!(r["replacements"][0]["item"]["revision"], 3);
            let (resume, _) = poll(&db, &p, r["next_cursor"].as_str().unwrap(), 100, max);
            assert_eq!(resume["replacements"][0]["item"]["id"], B);
            assert_eq!(resume["through"], through + 1);
            if through == 3 {
                let (last, _) = poll(&db, &p, resume["next_cursor"].as_str().unwrap(), 100, max);
                assert_eq!(last["through"], 5);
                assert_eq!(last["replacements"][0]["item"]["id"], A);
            }
        }
    }
}

#[test]
fn exact_utf8_limit_fits_but_one_extra_byte_blocks_without_output() {
    for max in [MAXIMUM_RESPONSE_BYTES, TOOL_RESPONSE_BUDGET_BYTES] {
        let (_fixture, db, p) = store();
        let c = token(&db, &p, 1, None);
        let (_, base) = poll(&db, &p, &c, 100, max);
        let bytes = max - base + "second".len();
        pad(&db, B, bytes);
        let (r, size) = poll(&db, &p, &c, 100, max);
        assert_eq!(size, max);
        assert_eq!(
            r["replacements"][0]["item"]["title"]
                .as_str()
                .unwrap()
                .len(),
            bytes
        );
        pad(&db, B, bytes + 1);
        let limit = PageSize::new(100).unwrap();
        let batch = hydrate_sync_window(&db, &authorization(), &p, &c, limit, limit).unwrap();
        let mut out = vec![];
        let err = write_sync_poll(&mut out, &batch, ResponseBudget::new(max).unwrap()).unwrap_err();
        assert!(out.is_empty());
        let EncodeError::Read(ReadError::PayloadTooLarge(details)) = err else {
            panic!("{err:?}")
        };
        assert_eq!(details.record_kind, RecordKind::Item);
        assert_eq!(details.record_id, B);
        assert_eq!(details.maximum_response_bytes, max);
        assert_eq!(details.minimum_required_bytes, max + 1);
    }
}

#[test]
fn missing_or_regressed_current_item_is_corruption() {
    for sql in [
        "PRAGMA foreign_keys=OFF; DELETE FROM items WHERE sequence=1",
        "UPDATE items SET revision=1 WHERE sequence=1",
    ] {
        let (_fixture, db, p) = store();
        revise(&db, A);
        let c = token(&db, &p, 2, None);
        db.execute_batch(sql).unwrap();
        let limit = PageSize::new(100).unwrap();
        assert!(matches!(
            hydrate_sync_window(&db, &authorization(), &p, &c, limit, limit),
            Err(SyncCursorError::Storage(JournalError::CorruptItem))
        ));
        assert!(db.is_autocommit());
    }
}
