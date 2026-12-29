//! Production read plans and VM work on deterministic SQLite fixtures.
use bif::{
    application::{
        ItemListFilters, ItemListOrdering, ItemProjectionKind, ItemProjectionPageRequest,
        ItemProjectionStore, ReadPageRequest,
    },
    domain::{NamedView, RequesterId},
    storage::{self, ProjectionRepository},
};
use rusqlite::Connection;

const INDEXES: [(&str, &str); 4] = [
    (
        "idx_items_read_list",
        "CREATE INDEX idx_items_read_list ON items
         (captured_at DESC, requester, project_id, sequence)",
    ),
    (
        "idx_items_read_ready",
        "CREATE INDEX idx_items_read_ready ON items
         (CASE priority WHEN 'P0' THEN 0 WHEN 'P1' THEN 1 WHEN 'P2' THEN 2
          WHEN 'P3' THEN 3 WHEN 'P4' THEN 4 ELSE 5 END,
          captured_at, requester, project_id, sequence) WHERE status = 'ready'",
    ),
    (
        "idx_items_read_active",
        "CREATE INDEX idx_items_read_active ON items
         (captured_at DESC, requester, project_id, sequence)
         WHERE status IN ('in_progress', 'blocked')",
    ),
    (
        "idx_items_read_mine",
        "CREATE INDEX idx_items_read_mine ON items
         (assignee, captured_at DESC, requester, project_id, sequence)
         WHERE status IN ('proposed', 'ready', 'in_progress', 'blocked')",
    ),
];

fn normalized(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn fresh_schema_has_exactly_the_four_measured_indexes_with_binary_collation() {
    let connection = storage::open(":memory:").unwrap();
    let mut actual: Vec<(String, String)> = connection
        .prepare(
            "SELECT name, sql FROM sqlite_schema
                  WHERE type = 'index' AND name LIKE 'idx_items_read_%'",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    actual.sort();
    let mut expected: Vec<_> = INDEXES
        .iter()
        .map(|(name, sql)| (name.to_string(), normalized(sql)))
        .collect();
    expected.sort();
    assert_eq!(
        actual
            .iter()
            .map(|(name, sql)| (name.clone(), normalized(sql)))
            .collect::<Vec<_>>(),
        expected
    );
    for (name, _) in INDEXES {
        let keys: Vec<(i64, String, bool)> = connection
            .prepare(&format!("PRAGMA index_xinfo({name})"))
            .unwrap()
            .query_map([], |row| Ok((row.get(1)?, row.get(4)?, row.get(5)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            keys.iter()
                .filter(|(_, _, key)| *key)
                .all(|(_, collation, _)| collation == "BINARY")
        );
        if name == "idx_items_read_ready" {
            assert_eq!(keys[0].0, -2, "priority rank must remain an expression");
        }
    }
}

/// Small deterministic data exercises all statuses, rank tiers, ties, and children.
fn seed(connection: &Connection) {
    connection
        .execute_batch(
            "INSERT INTO projects VALUES ('bif', 'opaque');
         WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM n WHERE x < 360)
         INSERT INTO items
         (item_id, requester, project_id, sequence, title, description, status,
          priority, assignee, revision, captured_at, updated_at)
         SELECT printf('ALICE:bif:%03d', x), 'ALICE', 'bif', x, 'Title', 'Description',
          CASE x % 6 WHEN 0 THEN 'proposed' WHEN 1 THEN 'ready'
           WHEN 2 THEN 'in_progress' WHEN 3 THEN 'blocked' WHEN 4 THEN 'done' ELSE 'rejected' END,
          CASE (x / 6) % 6 WHEN 0 THEN 'P0' WHEN 1 THEN 'P1' WHEN 2 THEN 'P2'
           WHEN 3 THEN 'P3' WHEN 4 THEN 'P4' ELSE NULL END,
          CASE (x / 6) % 2 WHEN 0 THEN 'alice' ELSE 'bob' END,
          1, CASE (x / 6) % 3 WHEN 0 THEN 'z' WHEN 1 THEN 'Z' ELSE 'a' END, 'updated'
         FROM n;
         INSERT INTO item_provenance
          SELECT item_id, 'delta', 'thread', 'message', 'url', 'repo', 'rev', 'context' FROM items;
         INSERT INTO item_acceptance_criteria SELECT item_id, 0, 'Criterion' FROM items;",
        )
        .unwrap();
}

#[test]
fn production_common_page_plans_use_intended_indexes_without_order_by_sort() {
    let connection = storage::open(":memory:").unwrap();
    seed(&connection);
    let repository = ProjectionRepository::new(&connection);
    // Cover startup planning as well as stores with collected statistics.
    for analyzed in [false, true] {
        if analyzed {
            connection.execute_batch("ANALYZE").unwrap();
        }
        for kind in [
            ItemProjectionKind::Summary,
            ItemProjectionKind::Work,
            ItemProjectionKind::Audit,
        ] {
            for (view, ordering, index) in [
                (
                    NamedView::All,
                    ItemListOrdering::NewestFirst,
                    "idx_items_read_list",
                ),
                (
                    NamedView::Ready,
                    ItemListOrdering::Next,
                    "idx_items_read_ready",
                ),
                (
                    NamedView::Active,
                    ItemListOrdering::NewestFirst,
                    "idx_items_read_active",
                ),
                (
                    NamedView::Mine,
                    ItemListOrdering::NewestFirst,
                    "idx_items_read_mine",
                ),
            ] {
                let request = ItemProjectionPageRequest {
                    view,
                    configured_requester: RequesterId::new("alice").unwrap(),
                    filters: ItemListFilters::default(),
                    projection: kind,
                    ordering,
                    page: ReadPageRequest::new(10, None).unwrap(),
                };
                let plan = repository.explain_projection_page(&request).unwrap();
                assert!(
                    plan.iter()
                        .any(|detail| detail.contains(&format!("USING INDEX {index}"))),
                    "{view:?} {kind:?} analyzed={analyzed}: {plan:?}"
                );
                assert!(
                    plan.iter()
                        .all(|detail| !(detail.contains("TEMP B-TREE")
                            && detail.contains("ORDER BY"))),
                    "{view:?} {kind:?} analyzed={analyzed}: {plan:?}"
                );
                assert!(
                    plan.iter().all(|detail| !detail.contains("events")),
                    "{plan:?}"
                );
                if kind == ItemProjectionKind::Audit {
                    assert!(
                        plan.iter()
                            .any(|detail| detail.contains("LEFT-JOIN")
                                && detail.contains("USING INDEX")),
                        "{plan:?}"
                    );
                }
                // Exercise the production read as well, including work/audit hydration.
                repository.select_projection_page(&request).unwrap();
            }
        }
    }
}

#[test]
fn journal_project_range_index_has_measured_plan_and_vm_work_not_a_wall_clock_gate() {
    use bif::domain::ProjectId;
    use bif::storage::journal::{JOURNAL_RANGE_SQL, JournalSnapshot};
    use rusqlite::{StatementStatus, params};
    use std::num::NonZeroU32;

    let connection = storage::open(":memory:").unwrap();
    connection
        .execute_batch(
            "INSERT INTO projects VALUES ('target', 'time'), ('noise', 'time');
         INSERT INTO items (item_id, requester, project_id, sequence, title, status,
          revision, captured_at, updated_at) VALUES
         ('ALICE:target:001', 'ALICE', 'target', 1, 'Title', 'proposed', 1, 'time', 'time'),
         ('ALICE:noise:001', 'ALICE', 'noise', 1, 'Title', 'proposed', 1, 'time', 'time');
         WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x < 20000)
         INSERT INTO operations
         SELECT printf('op-%d', x),
          CASE WHEN x % 1000 = 0 THEN 'ALICE:target:001' ELSE 'ALICE:noise:001' END,
          'triage', x, x+1, 'time' FROM n;
         INSERT INTO change_journal (operation_id, item_id, project_id, item_revision)
         SELECT o.operation_id, o.item_id, i.project_id, o.item_revision
         FROM operations o JOIN items i USING (item_id) ORDER BY o.item_revision;",
        )
        .unwrap();
    let sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'idx_change_journal_project_seq'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        normalized(&sql),
        "CREATE INDEX idx_change_journal_project_seq ON change_journal (project_id, change_seq)"
    );
    let measure = |connection: &Connection| {
        let mut statement = connection.prepare(JOURNAL_RANGE_SQL).unwrap();
        let sequences: Vec<i64> = statement
            .query_map(params!["target", 0, 20000, 10], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (
            sequences,
            statement.get_status(StatementStatus::VmStep),
            statement.get_status(StatementStatus::Sort),
        )
    };
    for analyzed in [false, true] {
        if analyzed {
            connection.execute_batch("ANALYZE").unwrap();
        }
        let plan: Vec<String> = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {JOURNAL_RANGE_SQL}"))
            .unwrap()
            .query_map(params!["target", 0, 20000, 10], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|detail| detail.contains("USING INDEX idx_change_journal_project_seq")),
            "{plan:?}"
        );
        assert!(
            plan.iter().all(|detail| !detail.contains("TEMP B-TREE")),
            "{plan:?}"
        );
        let (sequences, steps, sorts) = measure(&connection);
        assert_eq!(sequences, (1..=10).map(|n| n * 1000).collect::<Vec<_>>());
        assert_eq!(sorts, 0);
        assert!(steps < 300, "indexed steps={steps}");
        let snapshot = JournalSnapshot::begin(&connection).unwrap();
        let actual = snapshot
            .select_range(
                &snapshot.metadata().generation,
                &ProjectId::new("target").unwrap(),
                0,
                20000,
                NonZeroU32::new(10).unwrap(),
            )
            .unwrap();
        assert_eq!(
            actual
                .iter()
                .map(|change| change.change_seq)
                .collect::<Vec<_>>(),
            sequences
        );
        snapshot.finish().unwrap();
        println!("journal range analyzed={analyzed}: {steps} VM steps; plan={plan:?}");
    }
    connection
        .execute_batch("DROP INDEX idx_change_journal_project_seq")
        .unwrap();
    let (_, unindexed_steps, _) = measure(&connection);
    assert!(
        unindexed_steps > 30000,
        "comparison steps={unindexed_steps}"
    );
    println!("journal range without project index: {unindexed_steps} VM steps");
}

#[test]
fn dense_project_pages_stop_after_ordered_lookahead() {
    use bif::{
        application::{NamedViewStore, PageOffset, Pagination},
        domain::ProjectId,
        storage::ItemRepository,
    };
    use rusqlite::{
        StatementStatus,
        trace::{TraceEvent, TraceEventCodes},
    };
    use std::cell::Cell;
    thread_local! {
        static STEPS: Cell<i64> = const { Cell::new(0) };
    }
    fn profile(event: TraceEvent<'_>) {
        if let TraceEvent::Profile(stmt, _) = event {
            STEPS.set(STEPS.get() + i64::from(stmt.get_status(StatementStatus::VmStep)));
        }
    }
    let mut failures = vec![];
    let db = storage::open(":memory:").unwrap();
    db.execute_batch("INSERT INTO projects VALUES ('bif','time'); WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x < 10000)
        INSERT INTO items(item_id,requester,project_id,sequence,title,description,status,priority,revision,captured_at,updated_at)
        SELECT printf('ALICE:bif:%03d',x),'ALICE','bif',x,'Title','Description',CASE WHEN x%3=0 THEN 'ready' ELSE 'done' END,'P1',1,printf('%05d',x),'updated' FROM n;
        -- A small project spread through the same requester's dense rows in both orderings.
        INSERT INTO projects VALUES ('small','time');
        INSERT INTO items(item_id,requester,project_id,sequence,title,description,status,priority,revision,captured_at,updated_at)
        SELECT printf('ALICE:small:%03d',sequence),requester,'small',sequence,title,description,'ready','P1',1,printf('%05d.5',sequence * 333),updated_at FROM items WHERE sequence <= 30;
        INSERT INTO item_provenance SELECT item_id,'delta','thread','message','url','repo','rev','context' FROM items;
        INSERT INTO item_acceptance_criteria SELECT item_id,0,'Criterion' FROM items;").unwrap();

    // Ordered reads of the dense project use under 2,000 steps, including
    // hydration. Allow small tie sorts, but less than one step per project row.
    // With a requester too, SQLite must seek both columns: walking the
    // requester or an ordered index costs at least one step per dense row.
    let scopes = [("bif", None, 10000), ("small", Some("alice"), 3000)];
    for analyzed in [false, true] {
        if analyzed {
            db.execute_batch("ANALYZE").unwrap();
        }
        for (project, requester, max_steps) in scopes {
            for (view, ordering, legacy) in [
                (NamedView::All, ItemListOrdering::NewestFirst, false),
                (NamedView::Ready, ItemListOrdering::Next, false),
                (NamedView::Ready, ItemListOrdering::Next, true),
            ] {
                let mut request = ItemProjectionPageRequest {
                    view,
                    ordering,
                    configured_requester: RequesterId::new("alice").unwrap(),
                    filters: ItemListFilters {
                        project: Some(ProjectId::new(project).unwrap()),
                        requester: requester.map(|id| RequesterId::new(id).unwrap()),
                        ..Default::default()
                    },
                    projection: ItemProjectionKind::Summary,
                    page: ReadPageRequest::new(10, None).unwrap(),
                };
                for offset in [0, 10] {
                    // SQLite retains VM counters across cached statement executions.
                    db.flush_prepared_statement_cache();
                    db.trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(profile));
                    if legacy {
                        let page = ItemRepository::new(&db)
                            .select_item_page(
                                view,
                                &request.configured_requester,
                                &request.filters,
                                ordering,
                                Pagination::new(request.page.limit, PageOffset::new(offset)),
                            )
                            .unwrap();
                        assert_eq!(page.items.len(), 10);
                    } else {
                        let page = ProjectionRepository::new(&db)
                            .select_projection_page(&request)
                            .unwrap();
                        assert_eq!(page.records.len(), 10);
                        request.page.after = Some(page.records.last().unwrap().key.clone());
                    }
                    db.trace_v2(TraceEventCodes::empty(), None);
                    let steps = STEPS.take();
                    println!(
                        "{project} {ordering:?} legacy={legacy} offset={offset} analyzed={analyzed}: {steps} VM steps"
                    );
                    if !(1..max_steps).contains(&steps) {
                        failures.push(format!("{project} {ordering:?} legacy={legacy} offset={offset} analyzed={analyzed}: {steps} VM steps"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
