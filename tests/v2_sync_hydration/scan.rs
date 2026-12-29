use super::*;
use bif::{storage::journal::scan_sync_page, v2_response::write_sync_scan};
use rusqlite::StatementStatus;

fn page(db: &Connection, p: &ProjectId, c: Option<&str>, n: usize, max: usize) -> (Value, usize) {
    let batch = scan_sync_page(db, &authorization(), p, c, PageSize::new(n).unwrap()).unwrap();
    assert!(db.is_autocommit());
    let mut out = vec![];
    let stats = write_sync_scan(&mut out, &batch, ResponseBudget::new(max).unwrap()).unwrap();
    let envelope: Value = serde_json::from_slice(&out).unwrap();
    let r = &envelope["result"];
    assert_eq!(
        envelope,
        json!({"api_version":2,"schema_version":1,"ok":true,"result":{
        "items":r["items"],"next_cursor":r["next_cursor"],"sync_start_cursor":r["sync_start_cursor"]}})
    );
    assert_eq!(
        stats.json_bytes,
        serde_json::to_vec(&envelope).unwrap().len()
    );
    assert!(stats.json_bytes <= max);
    assert_eq!(stats.emitted_records, r["items"].as_array().unwrap().len());
    (r.clone(), stats.json_bytes)
}

fn ids(r: &Value) -> Vec<&str> {
    r["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect()
}

#[test]
fn live_scan_resumes_after_restart_and_replay_covers_both_sides_and_edits() {
    let (fixture, db, p) = store();
    let empty = ProjectId::new("other").unwrap();
    assert_eq!(
        page(&db, &empty, None, 1, MAXIMUM_RESPONSE_BYTES).0,
        json!({"items":[],"next_cursor":null,"sync_start_cursor":token(&db,&empty,2,None)})
    );
    let (first, _) = page(&db, &p, None, 1, MAXIMUM_RESPONSE_BYTES);
    let start = token(&db, &p, 2, None);
    assert_eq!(first["sync_start_cursor"], start);
    assert_eq!(
        first["items"],
        json!([{"id":A,"title":"original","priority":null,"assignee":null,"status":"proposed","revision":1}])
    );
    drop(db);
    let db = storage::open(&fixture.store).unwrap();
    for requester in ["AARON", "ZOE"] {
        let id = format!("{requester}:bif:001");
        db.execute("INSERT INTO items(item_id,requester,project_id,sequence,title,status,revision,captured_at,updated_at)
            VALUES(?1,?2,'bif',1,'new','done',1,'old','old')",params![id,requester]).unwrap();
        db.execute(
            "INSERT INTO operations VALUES(?1,?1,'capture',NULL,1,'now')",
            [&id],
        )
        .unwrap();
        db.execute("INSERT INTO change_journal(operation_id,item_id,project_id,item_revision) VALUES(?1,?1,'bif',1)",[&id]).unwrap();
    }
    db.execute("UPDATE items SET title='edited' WHERE item_id=?", [A])
        .unwrap();
    revise(&db, A);
    let (last, _) = page(
        &db,
        &p,
        Some(first["next_cursor"].as_str().unwrap()),
        10,
        MAXIMUM_RESPONSE_BYTES,
    );
    assert_eq!(ids(&last), [B, "ZOE:bif:001"]);
    assert_eq!(last["sync_start_cursor"], start);
    assert!(last["next_cursor"].is_null());
    let (replay, _) = poll(&db, &p, &start, 10, MAXIMUM_RESPONSE_BYTES);
    let changes = &replay["replacements"];
    assert_eq!(changes.as_array().unwrap().len(), 3);
    assert_eq!(changes[0]["item"]["id"], "AARON:bif:001");
    assert_eq!(changes[1]["item"], last["items"][1]);
    assert_eq!(changes[2]["item"]["id"], A);
    assert_eq!(changes[2]["item"]["title"], "edited");
    assert_eq!(changes[2]["item"]["revision"], 2);
}

#[test]
fn every_page_reads_start_then_rows_in_one_snapshot() {
    let (_fixture, db, p) = store();
    let limit = PageSize::new(1).unwrap();
    let (first, _) = page(&db, &p, None, 1, MAXIMUM_RESPONSE_BYTES);
    let traces = [None, first["next_cursor"].as_str()].map(|cursor| {
        TRACE.take();
        db.trace_v2(TraceEventCodes::all(), Some(trace));
        let batch = scan_sync_page(&db, &authorization(), &p, cursor, limit);
        db.trace_v2(TraceEventCodes::empty(), None);
        batch.unwrap();
        TRACE.take()
    });
    assert!(first["next_cursor"].is_string());
    assert_eq!(traces, [["begin", "metadata", "hydrate", "commit"]; 2]);
}

#[test]
fn scan_rechecks_authorization_identity_availability_and_coverage() {
    let (fixture, db, p) = store();
    let limit = PageSize::new(1).unwrap();
    let denied = AuthorizationRequest {
        command: Command::Capture,
        ..authorization()
    };
    assert!(matches!(
        scan_sync_page(
            &Connection::open_in_memory().unwrap(),
            &denied,
            &p,
            Some("bad"),
            limit
        ),
        Err(SyncCursorError::Unauthorized)
    ));
    let reject = |db: &Connection, p: &ProjectId, c: &str, reason: &str| {
        let Err(SyncCursorError::InvalidCursor(e)) =
            scan_sync_page(db, &authorization(), p, Some(c), limit)
        else {
            panic!("expected {reason}")
        };
        assert!(e.restart_required());
        assert_eq!(e.reason(), reason);
    };
    db.execute("VACUUM INTO ?", [fixture.backup.to_str().unwrap()])
        .unwrap();
    revise(&db, A);
    let (first, _) = page(&db, &p, None, 1, MAXIMUM_RESPONSE_BYTES);
    let c = first["next_cursor"].as_str().unwrap();
    reject(
        &storage::open(&fixture.backup).unwrap(),
        &p,
        c,
        "future_position",
    );
    reject(&db, &p, "bad", "malformed");
    reject(
        &db,
        &p,
        first["sync_start_cursor"].as_str().unwrap(),
        "wrong_kind",
    );
    reject(&db, &ProjectId::new("other").unwrap(), c, "wrong_query");
    let other = Fixture::new();
    reject(&storage::open(&other.store).unwrap(), &p, c, "wrong_store");
    let generation = JournalSnapshot::begin(&db)
        .unwrap()
        .metadata()
        .generation
        .clone();
    revise(&db, B);
    maintenance::prune(&fixture.store, &generation, 3).unwrap();
    assert_eq!(
        ids(&page(&db, &p, Some(c), 1, MAXIMUM_RESPONSE_BYTES).0),
        [B]
    );
    maintenance::prune(&fixture.store, &generation, 4).unwrap();
    reject(&db, &p, c, "expired");
    let (fresh, _) = page(&db, &p, None, 1, MAXIMUM_RESPONSE_BYTES);
    let fresh = fresh["next_cursor"].as_str().unwrap();
    db.execute_batch("UPDATE journal_metadata SET sync_enabled=0")
        .unwrap();
    reject(
        &storage::open(&other.store).unwrap(),
        &ProjectId::new("other").unwrap(),
        fresh,
        "wrong_store",
    );
    for input in [None, Some(fresh)] {
        assert!(matches!(
            scan_sync_page(&db, &authorization(), &p, input, limit),
            Err(SyncCursorError::SyncDisabled)
        ));
    }
    db.execute_batch("UPDATE journal_metadata SET generation=lower(hex(randomblob(16)))")
        .unwrap();
    reject(&db, &p, fresh, "wrong_generation");
}

#[test]
fn exact_utf8_budget_trims_to_emitted_boundary_or_rejects_first_record() {
    let (_fixture, db, p) = store();
    pad(&db, A, 4096);
    pad(&db, B, 4096);
    let (one, bytes) = page(&db, &p, None, 1, MAXIMUM_RESPONSE_BYTES);
    assert_eq!(page(&db, &p, None, 2, bytes), (one.clone(), bytes));
    let (last, _) = page(
        &db,
        &p,
        Some(one["next_cursor"].as_str().unwrap()),
        2,
        bytes,
    );
    assert_eq!(ids(&last), [B]);
    assert!(last["next_cursor"].is_null());
    let batch = scan_sync_page(&db, &authorization(), &p, None, PageSize::new(2).unwrap()).unwrap();
    let mut out = vec![];
    let err =
        write_sync_scan(&mut out, &batch, ResponseBudget::new(bytes - 1).unwrap()).unwrap_err();
    assert!(out.is_empty());
    let EncodeError::Read(ReadError::PayloadTooLarge(details)) = err else {
        panic!("{err:?}")
    };
    assert_eq!(details.record_kind, RecordKind::Item);
    assert_eq!(details.record_id, A);
    assert_eq!(details.maximum_response_bytes, bytes - 1);
    assert_eq!(details.minimum_required_bytes, bytes);
}

// Capture the bound production statement, including its real boundary and LIMIT.
thread_local! {static QUERY:RefCell<Vec<(String,i32)>>=const{RefCell::new(Vec::new())};}
fn profile(event: TraceEvent<'_>) {
    if let TraceEvent::Profile(stmt, _) = event
        && stmt
            .sql()
            .split_whitespace()
            .any(|word| word.eq_ignore_ascii_case("items"))
    {
        QUERY.with_borrow_mut(|q| {
            q.push((
                stmt.expanded_sql().unwrap(),
                stmt.get_status(StatementStatus::VmStep),
            ))
        });
    }
}

// One page with its production statement's VM steps and plan.
fn profiled(db: &Connection, p: &ProjectId, c: Option<&str>, n: usize) -> (Value, i32, String) {
    // SQLite retains VM counters across cached statement executions.
    db.flush_prepared_statement_cache();
    db.trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(profile));
    let (result, _) = page(db, p, c, n, MAXIMUM_RESPONSE_BYTES);
    db.trace_v2(TraceEventCodes::empty(), None);
    let captured = QUERY.take();
    let [(sql, steps)] = captured.as_slice() else {
        panic!("{captured:?}")
    };
    let plan = db
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join(" ");
    (result, *steps, plan)
}

#[test]
fn numeric_scan_seeks_within_dense_requester_before_and_after_analyze() {
    let (_fixture, db, p) = store();
    db.execute_batch("INSERT INTO projects VALUES('noise','now');
        WITH seq(n) AS (VALUES(999),(1000),(9999),(10000))
        INSERT INTO items(item_id,requester,project_id,sequence,title,status,revision,captured_at,updated_at)
        SELECT 'ALICE:bif:'||n,'ALICE','bif',n,'title','ready',1,'now','now' FROM seq;").unwrap();
    let (first, _) = page(&db, &p, None, 3, MAXIMUM_RESPONSE_BYTES);
    assert_eq!(ids(&first), [A, B, "ALICE:bif:999"]);
    let (second, _) = page(
        &db,
        &p,
        Some(first["next_cursor"].as_str().unwrap()),
        2,
        MAXIMUM_RESPONSE_BYTES,
    );
    assert_eq!(ids(&second), ["ALICE:bif:1000", "ALICE:bif:9999"]);
    let deep = second["next_cursor"].as_str().unwrap();
    db.execute_batch("WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<10032)
        INSERT INTO items(item_id,requester,project_id,sequence,title,status,revision,captured_at,updated_at)
        SELECT printf('ALICE:%s:%03d',project_id,n),'ALICE',project_id,n,'title','ready',1,'now','now'
        FROM seq CROSS JOIN projects WHERE project_id='noise' OR n NOT IN (1,2,999,1000,9999,10000);").unwrap();
    for analyzed in [false, true] {
        if analyzed {
            db.execute_batch("ANALYZE").unwrap();
        }
        for (cursor, expected) in [(None, A), (Some(deep), "ALICE:bif:10000")] {
            let (result, steps, plan) = profiled(&db, &p, cursor, 10);
            assert_eq!(ids(&result)[0], expected);
            eprintln!("analyzed={analyzed} start={expected} steps={steps} {plan}");
            assert!(
                plan.contains("idx_items_sync_scan") && !plan.contains("TEMP B-TREE"),
                "{plan}"
            );
            // A 10-row seek should stay well below even one step per skipped row.
            assert!((1..5000).contains(&steps), "{steps} {plan}");
        }
    }
}

#[test]
fn first_page_ignores_requesters_added_after_sampled_statistics() {
    let (_fixture, db, p) = store();
    db.execute_batch("INSERT INTO projects VALUES('noise','now');
        WITH RECURSIVE seq(n) AS (VALUES(3) UNION ALL SELECT n+1 FROM seq WHERE n<40)
        INSERT INTO items(item_id,requester,project_id,sequence,title,status,revision,captured_at,updated_at)
        SELECT printf('ALICE:bif:%03d',n),'ALICE','bif',n,'title','ready',1,'now','now' FROM seq;
        PRAGMA analysis_limit=100; ANALYZE;").unwrap();
    let (before, small, _) = profiled(&db, &p, None, 100);
    assert_eq!(ids(&before).len(), 40);
    db.execute_batch("WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<1000)
        INSERT INTO items(item_id,requester,project_id,sequence,title,status,revision,captured_at,updated_at)
        SELECT printf('R%04d:noise:001',n),printf('R%04d',n),'noise',1,'title','ready',1,'now','now' FROM seq;").unwrap();
    let (after, grown, plan) = profiled(&db, &p, None, 100);
    eprintln!("sampled statistics: {small} -> {grown} steps {plan}");
    assert_eq!(after["items"], before["items"]);
    // Less than one step per requester that has no items in this project.
    assert!(
        plan.contains("idx_items_sync_scan") && grown < 1000,
        "{small} -> {grown} steps {plan}"
    );
}

// Compare with an ordinary page. Each extra ASCII project byte adds two
// hex digits per cursor and one byte to the emitted item ID.
fn oversized_start(populated: bool) -> (EncodeError, usize, String) {
    let (_fixture, db, bif) = store();
    let short = if populated {
        bif
    } else {
        ProjectId::new("xxx").unwrap()
    };
    let (reference, bytes) = page(&db, &short, None, 1, MAXIMUM_RESPONSE_BYTES);
    assert_eq!(reference["next_cursor"].is_string(), populated);
    let name = "x".repeat(524_288);
    let delta = name.len() - short.as_str().len();
    assert!(reference["sync_start_cursor"].as_str().unwrap().len() + 2 * delta > MAX_CURSOR_BYTES);
    let project = ProjectId::new(&name).unwrap();
    if populated {
        db.execute("INSERT INTO projects VALUES(?1,'now')", [&name])
            .unwrap();
        db.execute("INSERT INTO items(item_id,requester,project_id,sequence,title,status,revision,captured_at,updated_at)
            SELECT replace(item_id,'bif',?1),requester,?1,sequence,title,status,revision,captured_at,updated_at
            FROM items WHERE project_id='bif'", [&name]).unwrap();
    }
    let batch = scan_sync_page(
        &db,
        &authorization(),
        &project,
        None,
        PageSize::new(1).unwrap(),
    )
    .unwrap();
    let mut out = vec![];
    let err = write_sync_scan(&mut out, &batch, ResponseBudget::default()).unwrap_err();
    assert!(out.is_empty());
    (
        err,
        bytes + delta * if populated { 5 } else { 2 },
        A.replace("bif", &name),
    )
}

#[test]
fn oversized_start_on_empty_scan_reports_exact_envelope_size() {
    let (err, bytes, _) = oversized_start(false);
    let EncodeError::EnvelopeTooLarge {
        maximum_response_bytes,
        minimum_required_bytes,
    } = err
    else {
        panic!("{err:?}")
    };
    assert_eq!(maximum_response_bytes, MAXIMUM_RESPONSE_BYTES);
    assert_eq!(minimum_required_bytes, bytes);
}

#[test]
fn oversized_start_on_populated_scan_includes_next_cursor_in_first_item_size() {
    let (err, bytes, id) = oversized_start(true);
    let EncodeError::Read(ReadError::PayloadTooLarge(details)) = err else {
        panic!("{err:?}")
    };
    assert_eq!(details.record_kind, RecordKind::Item);
    assert!(details.record_id == id);
    assert_eq!(details.maximum_response_bytes, MAXIMUM_RESPONSE_BYTES);
    assert_eq!(details.minimum_required_bytes, bytes);
}

#[test]
fn scan_resumes_in_requester_order_when_one_name_is_a_prefix() {
    let (_fixture, db, p) = store();
    db.execute_batch("INSERT INTO items(item_id,requester,project_id,sequence,title,status,revision,captured_at,updated_at)
        VALUES('ALICE-A:bif:001','ALICE-A','bif',1,'title','ready',1,'now','now')").unwrap();
    let (first, _) = page(&db, &p, None, 2, MAXIMUM_RESPONSE_BYTES);
    assert_eq!(ids(&first), [A, B]);
    let (last, _) = page(
        &db,
        &p,
        Some(first["next_cursor"].as_str().unwrap()),
        2,
        MAXIMUM_RESPONSE_BYTES,
    );
    assert_eq!(ids(&last), ["ALICE-A:bif:001"]);
}
