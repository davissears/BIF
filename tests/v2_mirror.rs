//! Durable mirror behavior through its public API: bootstrap, revisions, guards.
#![cfg(unix)]

#[allow(dead_code)]
mod maintenance_support;
#[allow(dead_code, unused_imports)]
mod mutation_journal_support;
#[allow(dead_code)]
mod v2_mirror_support;

use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind, panic_any},
    path::PathBuf,
};

use bif::{
    application::{
        Actor, ActorKind, AuthorizationRequest, Command, Execution, ItemSummary, ObservedExecution,
        PageSize,
    },
    domain::{
        AssigneeId, ItemMutation, Priority, ProjectId, Revision, Status, Triage, TriageField,
    },
    limits::MAXIMUM_RESPONSE_BYTES,
    mirror::{
        Acceptance, MirrorError, MirrorWriter, OpaqueToken, PollPage, Replacement, ScanPage,
        SourcePage, StepError, SyncSource,
    },
    storage::{
        self,
        journal::{hydrate_sync_window, scan_sync_page},
        maintenance,
    },
    v2_response::{ResponseBudget, write_sync_poll, write_sync_scan},
};
use rusqlite::Connection;
use serde_json::Value;
use v2_mirror_support::*;

fn fixture() -> Value {
    serde_json::from_str(include_str!("../docs/fixtures/bif-v2-sync-contract.json")).unwrap()
}

#[test]
fn fixture_consumer_cases_match_the_contract_oracle() {
    let fixture = fixture();
    for case in fixture["consumer_cases"].as_array().unwrap() {
        let name = case["id"].as_str().unwrap();
        let text = |field: &str| case[field].as_str().unwrap();
        let (persisted, source) = (text("persisted_checkpoint"), text("response_source"));
        let mirror = MirrorFile::new();
        let mut writer = mirror.writer();
        bootstrap(&mut writer, parse_summaries(&case["before_items"]), source);

        let pending = writer.begin_request(limit(100)).unwrap();
        if source != persisted {
            assert!(writer.abandon(&pending).unwrap());
            deliver_poll(&mut writer, poll(source, persisted, vec![])).unwrap();
        }
        if case["bootstrap_identity"] != case["response_bootstrap_identity"] {
            assert!(writer.abandon(&pending).unwrap());
            bootstrap(&mut writer, vec![], persisted);
        }
        if case["baseline_exists"] == false {
            execute(&mirror.path, "UPDATE baselines SET phase = 'catching_up'");
        }

        let page = poll(
            source,
            text("response_next"),
            parse_replacements(&case["replacements"]),
        );
        let outcome = match writer.accept(&pending, SourcePage::Poll(page)) {
            Ok(Acceptance::CaughtUp) => "committed",
            Ok(Acceptance::Discarded) => "discarded",
            Err(MirrorError::RevisionConflict(_)) => "conflicting_same_revision",
            Err(MirrorError::BootstrapRequired) => "bootstrap_required",
            other => panic!("{name}: {other:?}"),
        };
        assert_eq!(outcome, text("expected_outcome"), "{name}");

        if outcome == "bootstrap_required" {
            assert!(matches!(
                read(&mirror.path),
                Err(MirrorError::BootstrapRequired)
            ));
            let surviving: String = Connection::open(&mirror.path)
                .unwrap()
                .query_row("SELECT cursor FROM baselines", [], |row| row.get(0))
                .unwrap();
            assert_eq!(surviving, text("expected_checkpoint"), "{name}");
        } else {
            let baseline = mirror.read();
            assert_eq!(
                baseline.checkpoint,
                token(text("expected_checkpoint")),
                "{name}"
            );
            assert_eq!(
                baseline.items,
                parse_summaries(&case["expected_items"]),
                "{name}"
            );
        }
    }
}

#[test]
fn bootstrap_publishes_only_after_scan_and_complete_catch_up() {
    let fixture = fixture();
    let bootstrap = &fixture["bootstrap"];
    let page = |index: usize| parse_scan(&bootstrap["pages"][index]["response"]);
    let start = bootstrap["starting_checkpoint"].as_str().unwrap();
    let end = bootstrap["catch_up_checkpoint"].as_str().unwrap();
    let changes: Vec<Replacement> = parse_summaries(&bootstrap["catch_up_replacements"])
        .into_iter()
        .map(Replacement::Upsert)
        .collect();
    let mirror = MirrorFile::new();
    let unpublished = || {
        assert!(matches!(
            read(&mirror.path),
            Err(MirrorError::BootstrapRequired)
        ));
    };

    let mut writer = mirror.writer();
    assert!(matches!(
        writer.begin_request(limit(1)),
        Err(MirrorError::BootstrapRequired)
    ));
    unpublished();
    writer.begin_bootstrap().unwrap();

    // Every request resumes from persisted state alone.
    drop(writer);
    let mut writer = mirror.writer();
    let pending = writer.begin_request(limit(1)).unwrap();
    expect_scan(&pending, None);
    let accepted = writer.accept(&pending, SourcePage::Scan(page(0))).unwrap();
    assert_eq!(accepted, Acceptance::Advanced);
    unpublished();

    drop(writer);
    let mut writer = mirror.writer();
    let pending = writer.begin_request(limit(1)).unwrap();
    expect_scan(
        &pending,
        page(0).next_cursor.as_ref().map(OpaqueToken::as_str),
    );
    let accepted = writer.accept(&pending, SourcePage::Scan(page(1))).unwrap();
    assert_eq!(accepted, Acceptance::Advanced);
    unpublished();

    drop(writer);
    let mut writer = mirror.writer();
    let pending = writer.begin_request(limit(1)).unwrap();
    expect_poll(&pending, start);
    let partial = window(start, "replay-5-h7", 5, 7, vec![changes[0].clone()]);
    let accepted = writer.accept(&pending, SourcePage::Poll(partial)).unwrap();
    assert_eq!(accepted, Acceptance::Advanced);
    unpublished();

    drop(writer);
    let mut writer = mirror.writer();
    let pending = writer.begin_request(limit(1)).unwrap();
    expect_poll(&pending, "replay-5-h7");
    let last = window("replay-5-h7", end, 7, 7, vec![changes[1].clone()]);
    let accepted = writer.accept(&pending, SourcePage::Poll(last)).unwrap();
    assert_eq!(accepted, Acceptance::Published);
    let baseline = mirror.read();
    assert_eq!(baseline.checkpoint, token(end));
    assert_eq!(
        baseline.items,
        parse_summaries(&bootstrap["published_items"])
    );
}

#[test]
fn empty_project_publishes_a_complete_empty_baseline() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    writer.begin_bootstrap().unwrap();
    let accepted = deliver_scan(&mut writer, scan(vec![], None, "s")).unwrap();
    assert_eq!(accepted, Acceptance::Advanced);
    assert!(matches!(
        read(&mirror.path),
        Err(MirrorError::BootstrapRequired)
    ));
    // The no-change replay returns its own checkpoint and still publishes.
    let accepted = deliver_poll(&mut writer, window("s", "s", 0, 0, vec![])).unwrap();
    assert_eq!(accepted, Acceptance::Published);
    drop(writer);
    let baseline = mirror.read();
    assert_eq!(baseline.checkpoint, token("s"));
    assert_eq!(baseline.items, []);
    expect_poll(&mirror.writer().begin_request(limit(1)).unwrap(), "s");
}

#[test]
fn rebuild_replaces_contents_and_keeps_old_baseline_readable() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(
        &mut writer,
        vec![item(A, "old", 5), item(B, "gone", 1)],
        "c1",
    );
    let old = mirror.read();

    writer.begin_bootstrap().unwrap();
    let abandoned = scan(vec![item(D, "abandoned", 1)], Some("more"), "s-abandoned");
    deliver_scan(&mut writer, abandoned).unwrap();
    // A newer bootstrap replaces staging rather than resuming or merging it.
    writer.begin_bootstrap().unwrap();
    let pending = writer.begin_request(limit(100)).unwrap();
    expect_scan(&pending, None);
    let restored = scan(vec![item(A, "restored", 2), item(C, "new", 1)], None, "s2");
    writer.accept(&pending, SourcePage::Scan(restored)).unwrap();
    assert_eq!(mirror.read(), old);

    let accepted = deliver_poll(&mut writer, poll("s2", "c2", vec![])).unwrap();
    assert_eq!(accepted, Acceptance::Published);
    let new = mirror.read();
    assert_ne!(new.identity, old.identity);
    assert_eq!(new.checkpoint, token("c2"));
    assert_eq!(new.items, [item(A, "restored", 2), item(C, "new", 1)]);
}

#[test]
fn higher_replaces_lower_is_ignored_and_equal_is_harmless() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    let before = [A, B, C, D].map(|id| item(id, "before", 2));
    bootstrap(&mut writer, before.to_vec(), "c1");
    let cleared = summary(A, "before", "ready", None, None, 3);
    let revision_only = item(D, "before", 3);
    let created = summary(E, "created", "proposed", None, None, 1);
    let page = poll(
        "c1",
        "c2",
        vec![
            Replacement::Upsert(cleared.clone()),
            upsert(B, "stale", 1),
            upsert(C, "before", 2),
            Replacement::Upsert(revision_only.clone()),
            Replacement::Upsert(created.clone()),
        ],
    );
    assert_eq!(
        deliver_poll(&mut writer, page).unwrap(),
        Acceptance::CaughtUp
    );
    let after = mirror.read();
    assert_eq!(after.checkpoint, token("c2"));
    let [_, b, c, _] = before;
    assert_eq!(after.items, [cleared, b, c, revision_only, created]);
}

#[test]
fn conflict_rolls_back_every_replacement_and_the_checkpoint() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    let live = item(B, "same", 2);
    let null = summary(C, "null", "ready", None, None, 2);
    bootstrap(
        &mut writer,
        vec![
            item(A, "first", 2),
            live.clone(),
            null.clone(),
            item(D, "last", 2),
            item(E, "kept", 2),
        ],
        "c1",
    );
    let deleted = "ALICE:bif:006";
    let seed = poll("c1", "c2", vec![tombstone(deleted, 2)]);
    deliver_poll(&mut writer, seed).unwrap();

    let changed = |change: fn(&mut ItemSummary)| {
        let mut summary = live.clone();
        change(&mut summary);
        Replacement::Upsert(summary)
    };
    let conflicts = [
        ("title", B, changed(|item| item.title = "other".into())),
        ("status", B, changed(|item| item.status = Status::Done)),
        (
            "priority",
            B,
            changed(|item| item.priority = Some(Priority::P2)),
        ),
        ("priority cleared", B, changed(|item| item.priority = None)),
        (
            "assignee",
            B,
            changed(|item| item.assignee = Some(AssigneeId::new("bob").unwrap())),
        ),
        ("assignee cleared", B, changed(|item| item.assignee = None)),
        (
            "priority set",
            C,
            Replacement::Upsert(ItemSummary {
                priority: Some(Priority::P1),
                ..null
            }),
        ),
        ("tombstone over live", B, tombstone(B, 2)),
        ("live over tombstone", deleted, upsert(deleted, "back", 2)),
    ];
    for (name, conflicting, replacement) in conflicts {
        let pending = writer.begin_request(limit(100)).unwrap();
        let (baseline, rows) = (mirror.read(), dump(&mirror.path));
        let page = poll(
            "c2",
            "c3",
            vec![
                upsert(A, "must roll back before", 3),
                upsert("ALICE:bif:007", "must not be created", 1),
                replacement,
                upsert(D, "must roll back after", 3),
                tombstone(E, 3),
            ],
        );
        match writer.accept(&pending, SourcePage::Poll(page)) {
            Err(MirrorError::RevisionConflict(item)) => assert_eq!(item, id(conflicting), "{name}"),
            other => panic!("{name}: {other:?}"),
        }
        assert_eq!(mirror.read(), baseline, "{name}");
        assert_eq!(dump(&mirror.path), rows, "{name}");
        assert!(writer.abandon(&pending).unwrap(), "{name}");
    }
}

#[test]
fn tombstones_block_resurrection_across_reopen() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![item(A, "live", 3)], "c0");
    let deletion = poll("c0", "c1", vec![tombstone(A, 4), tombstone(B, 2)]);
    deliver_poll(&mut writer, deletion).unwrap();
    assert_eq!(mirror.read().items, []);
    drop(writer);

    let mut writer = mirror.writer();
    let harmless = [
        upsert(A, "live", 3),
        tombstone(A, 4),
        tombstone(A, 3),
        upsert(B, "never seen live", 1),
    ];
    for (index, replacement) in harmless.into_iter().enumerate() {
        let (source, next) = (format!("c{}", index + 1), format!("c{}", index + 2));
        let accepted = deliver_poll(&mut writer, poll(&source, &next, vec![replacement])).unwrap();
        assert_eq!(accepted, Acceptance::CaughtUp);
        let baseline = mirror.read();
        assert_eq!(baseline.items, [], "case {index}");
        assert_eq!(baseline.checkpoint, token(&next));
    }
    // The watermark did not regress: revision 4 still conflicts, 5 replaces it.
    let pending = writer.begin_request(limit(100)).unwrap();
    let equal = poll("c5", "c6", vec![upsert(A, "live", 4)]);
    assert!(matches!(
        writer.accept(&pending, SourcePage::Poll(equal)),
        Err(MirrorError::RevisionConflict(_))
    ));
    let higher = poll("c5", "c6", vec![upsert(A, "recreated", 5)]);
    writer.accept(&pending, SourcePage::Poll(higher)).unwrap();
    assert_eq!(mirror.read().items, [item(A, "recreated", 5)]);
}

#[test]
fn late_success_and_abandon_are_discarded_after_new_attempt_reopen_or_publish() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![item(A, "current", 1)], "c1");
    let late = || SourcePage::Poll(poll("c1", "late", vec![upsert(A, "late", 9)]));
    macro_rules! assert_stale {
        ($writer:expr, $pending:expr) => {
            let before = dump(&mirror.path);
            assert_eq!(
                $writer.accept($pending, late()).unwrap(),
                Acceptance::Discarded
            );
            // Staleness is decided before the page itself is judged.
            let SourcePage::Poll(mut invalid) = late() else {
                unreachable!()
            };
            invalid.schema_version = 2;
            assert_eq!(
                $writer.accept($pending, SourcePage::Poll(invalid)).unwrap(),
                Acceptance::Discarded
            );
            assert!(!$writer.abandon($pending).unwrap());
            assert_eq!(dump(&mirror.path), before);
        };
    }

    let abandoned = writer.begin_request(limit(100)).unwrap();
    assert!(writer.abandon(&abandoned).unwrap());
    assert_stale!(writer, &abandoned);

    // The same checkpoint and baseline are pending again under a new attempt.
    let current = writer.begin_request(limit(100)).unwrap();
    assert_stale!(writer, &abandoned);
    drop(writer);
    let mut writer = mirror.writer();
    assert_stale!(writer, &current);

    let before_publish = writer.begin_request(limit(100)).unwrap();
    assert!(writer.abandon(&before_publish).unwrap());
    bootstrap(&mut writer, vec![item(A, "rebuilt", 1)], "c1");
    assert_stale!(writer, &before_publish);
    let _current = writer.begin_request(limit(100)).unwrap();
    assert_stale!(writer, &before_publish);
    assert_eq!(mirror.read().items, [item(A, "rebuilt", 1)]);
}

/// The API retires the attempt together with the other coordinates, so drift is
/// injected beneath a still-current attempt to show each guard acts alone.
#[test]
fn identity_and_checkpoint_drift_is_discarded_under_a_current_attempt() {
    for drift in [
        "UPDATE baselines SET baseline_id = 'ffffffffffffffffffffffffffffffff'",
        "UPDATE baselines SET cursor = 'moved'",
        "INSERT INTO baselines (slot, baseline_id, phase, record_count)
         VALUES ('staging', 'ffffffffffffffffffffffffffffffff', 'scanning', 0)",
    ] {
        let mirror = MirrorFile::new();
        let mut writer = mirror.writer();
        bootstrap(&mut writer, vec![], "c1");
        let pending = writer.begin_request(limit(100)).unwrap();
        execute(&mirror.path, drift);
        let before = dump(&mirror.path);
        let page = poll("c1", "c2", vec![upsert(A, "late", 1)]);
        assert_eq!(
            writer.accept(&pending, SourcePage::Poll(page)).unwrap(),
            Acceptance::Discarded,
            "{drift}"
        );
        assert!(!writer.abandon(&pending).unwrap(), "{drift}");
        assert_eq!(dump(&mirror.path), before, "{drift}");
    }
}

/// Two fresh rebuilds send the same first request, so only the staging identity
/// tells a page of the replaced one apart.
#[test]
fn scan_page_for_a_replaced_staging_baseline_is_discarded() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![item(A, "published", 1)], "c1");
    writer.begin_bootstrap().unwrap();
    let pending = writer.begin_request(limit(100)).unwrap();
    expect_scan(&pending, None);
    execute(
        &mirror.path,
        "UPDATE baselines SET baseline_id = 'ffffffffffffffffffffffffffffffff'
         WHERE slot = 'staging'",
    );
    let before = dump(&mirror.path);
    let page = scan(vec![item(B, "late", 1)], None, "s2");
    assert_eq!(
        writer.accept(&pending, SourcePage::Scan(page)).unwrap(),
        Acceptance::Discarded
    );
    assert!(!writer.abandon(&pending).unwrap());
    assert_eq!(dump(&mirror.path), before);
}

#[test]
fn duplicate_no_change_response_is_discarded() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![item(A, "same", 1)], "c1");
    let before = mirror.read();
    let pending = writer.begin_request(limit(100)).unwrap();
    let unchanged = || SourcePage::Poll(poll("c1", "c1", vec![]));
    assert_eq!(
        writer.accept(&pending, unchanged()).unwrap(),
        Acceptance::CaughtUp
    );
    assert_eq!(
        writer.accept(&pending, unchanged()).unwrap(),
        Acceptance::Discarded
    );
    // A later identical response counts only for its own request.
    let next = writer.begin_request(limit(100)).unwrap();
    assert_eq!(
        writer.accept(&pending, unchanged()).unwrap(),
        Acceptance::Discarded
    );
    assert_eq!(
        writer.accept(&next, unchanged()).unwrap(),
        Acceptance::CaughtUp
    );
    assert_eq!(mirror.read(), before);
}

#[test]
fn second_request_is_refused_while_one_is_pending() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![], "c1");
    let pending = writer.begin_request(limit(100)).unwrap();
    let before = dump(&mirror.path);
    assert!(matches!(
        writer.begin_request(limit(100)),
        Err(MirrorError::RequestActive)
    ));
    assert!(matches!(
        writer.begin_bootstrap(),
        Err(MirrorError::RequestActive)
    ));
    assert_eq!(dump(&mirror.path), before);
    let page = SourcePage::Poll(poll("c1", "c2", vec![]));
    assert_eq!(writer.accept(&pending, page).unwrap(), Acceptance::CaughtUp);
    writer.begin_request(limit(100)).unwrap();
}

/// Each bad page must be refused without side effects, leaving the request usable.
macro_rules! assert_invalid {
    ($mirror:expr, $writer:expr, $pending:expr, $pages:expr) => {
        for (name, page) in $pages {
            let before = dump(&$mirror.path);
            let result = $writer.accept(&$pending, page);
            assert!(
                matches!(result, Err(MirrorError::InvalidPage(_))),
                "{name}: {result:?}"
            );
            assert_eq!(dump(&$mirror.path), before, "{name}");
        }
    };
}

#[test]
fn scan_rejects_changed_start_repeated_continuation_and_out_of_order_items() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    writer.begin_bootstrap().unwrap();
    let page = |ids: &[&str], next: Option<&str>, start: &str| {
        let items = ids.iter().map(|id| item(id, "title", 1)).collect();
        SourcePage::Scan(scan(items, next, start))
    };
    let (nine, ten) = ("ALICE:bif:009", "ALICE:bif:010");
    let (thousand, zoe) = ("ALICE:bif:1000", "ZOE:bif:001");

    let first = writer.begin_request(limit(100)).unwrap();
    assert_invalid!(
        mirror,
        writer,
        first,
        [
            ("descending first page", page(&[ten, nine], None, "s")),
            ("empty page with continuation", page(&[], Some("n1"), "s")),
            ("poll for a scan", SourcePage::Poll(poll("s", "c1", vec![]))),
        ]
    );
    writer
        .accept(&first, page(&[nine, ten], Some("n1"), "s"))
        .unwrap();

    let second = writer.begin_request(limit(100)).unwrap();
    expect_scan(&second, Some("n1"));
    assert_invalid!(
        mirror,
        writer,
        second,
        [
            ("changed start", page(&[thousand], None, "other")),
            ("repeated continuation", page(&[thousand], Some("n1"), "s")),
            ("repeated item", page(&[ten, thousand], None, "s")),
            (
                "item before the boundary",
                page(&["AARON:bif:001"], None, "s")
            ),
            ("descending page", page(&[zoe, thousand], None, "s")),
            ("empty page with continuation", page(&[], Some("n2"), "s")),
        ]
    );
    // Sequence order is numeric, not textual.
    let accepted = writer.accept(&second, page(&[thousand, zoe], None, "s"));
    assert_eq!(accepted.unwrap(), Acceptance::Advanced);
    deliver_poll(&mut writer, poll("s", "c1", vec![])).unwrap();
    assert_eq!(
        mirror.read().items,
        [nine, ten, thousand, zoe].map(|id| item(id, "title", 1))
    );
}

#[test]
fn poll_rejects_changed_high_water_stalled_coverage_and_wrong_echo() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![], "c1");
    let page = |source: &str, next: &str, through, high_water| {
        SourcePage::Poll(window(
            source,
            next,
            through,
            high_water,
            vec![upsert(B, "bad", 2)],
        ))
    };
    let empty = |source: &str, next: &str, through, high_water| {
        SourcePage::Poll(window(source, next, through, high_water, vec![]))
    };
    let mislabelled = |through, complete| {
        let mut page = window("c1", "w1", through, 5, vec![upsert(B, "bad", 2)]);
        page.complete = complete;
        SourcePage::Poll(page)
    };

    let first = writer.begin_request(limit(100)).unwrap();
    assert_invalid!(
        mirror,
        writer,
        first,
        [
            ("wrong echo", page("other", "w1", 2, 5)),
            ("coverage beyond high water", page("c1", "w1", 6, 5)),
            ("negative coverage", page("c1", "w1", -1, 5)),
            ("complete below high water", mislabelled(2, true)),
            ("incomplete at high water", mislabelled(5, false)),
            ("incomplete without items", empty("c1", "w1", 2, 5)),
            ("incomplete repeating its token", page("c1", "c1", 2, 5)),
            ("changes repeating their token", page("c1", "c1", 5, 5)),
            (
                "scan for a poll",
                SourcePage::Scan(scan(vec![], None, "c1"))
            ),
        ]
    );
    let partial = window("c1", "w1", 2, 5, vec![upsert(A, "first", 1)]);
    let accepted = writer.accept(&first, SourcePage::Poll(partial)).unwrap();
    assert_eq!(accepted, Acceptance::Advanced);
    // An already published baseline stays readable mid-window.
    assert_eq!(mirror.read().checkpoint, token("w1"));

    // The window itself is durable, so a reopened writer enforces it too.
    drop(writer);
    let mut writer = mirror.writer();
    let second = writer.begin_request(limit(100)).unwrap();
    expect_poll(&second, "w1");
    assert_invalid!(
        mirror,
        writer,
        second,
        [
            ("raised high water", page("w1", "c2", 6, 6)),
            ("lowered high water", page("w1", "c2", 4, 4)),
            ("stalled coverage", page("w1", "w2", 2, 5)),
            ("regressed coverage", page("w1", "w2", 1, 5)),
            ("window repeating its token", empty("w1", "w1", 5, 5)),
            ("previous echo", page("c1", "c2", 5, 5)),
        ]
    );
    // Trailing changes may all belong to other projects.
    let accepted = writer.accept(&second, empty("w1", "c2", 5, 5)).unwrap();
    assert_eq!(accepted, Acceptance::CaughtUp);
    // Completion ends the window: the next poll fixes its own high water.
    let accepted = deliver_poll(
        &mut writer,
        window("c2", "w3", 6, 9, vec![upsert(A, "a", 2)]),
    );
    assert_eq!(accepted.unwrap(), Acceptance::Advanced);
}

#[test]
fn pages_reject_wrong_project_schema_duplicates_limits_and_integer_overflow() {
    let beyond = i64::MAX as u64 + 1;
    let half = "x".repeat(MAXIMUM_RESPONSE_BYTES / 2 + 1);
    let bad_items = [
        ("wrong project", vec![item("ALICE:other:001", "title", 1)]),
        ("duplicate", vec![item(A, "title", 1), item(A, "title", 1)]),
        (
            "over limit",
            [A, B, C].map(|id| item(id, "title", 1)).into(),
        ),
        ("empty title", vec![item(A, "", 1)]),
        (
            "oversized titles",
            vec![item(A, &half, 1), item(B, &half, 1)],
        ),
        ("revision overflow", vec![item(A, "title", beyond)]),
        (
            "sequence overflow",
            vec![item(&format!("ALICE:bif:{beyond}"), "title", 1)],
        ),
    ];
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    writer.begin_bootstrap().unwrap();

    let pending = writer.begin_request(limit(2)).unwrap();
    let mut wrong_schema = scan(vec![], None, "s");
    wrong_schema.schema_version = 2;
    assert_invalid!(
        mirror,
        writer,
        pending,
        [("schema", SourcePage::Scan(wrong_schema))]
    );
    let scans = bad_items
        .iter()
        .map(|(name, items)| (*name, SourcePage::Scan(scan(items.clone(), None, "s"))));
    assert_invalid!(mirror, writer, pending, scans);
    let good = SourcePage::Scan(scan(vec![], None, "s"));
    writer.accept(&pending, good).unwrap();
    deliver_poll(&mut writer, poll("s", "c1", vec![])).unwrap();

    let pending = writer.begin_request(limit(2)).unwrap();
    let mut wrong_schema = poll("c1", "c2", vec![]);
    wrong_schema.schema_version = 2;
    let bad_deletions = [
        ("deletion project", vec![tombstone("ALICE:other:001", 1)]),
        ("deletion overflow", vec![tombstone(A, beyond)]),
        (
            "deletion duplicate",
            vec![upsert(A, "t", 1), tombstone(A, 2)],
        ),
    ];
    let polls = bad_items
        .into_iter()
        .map(|(name, items)| {
            let replacements = items.into_iter().map(Replacement::Upsert).collect();
            (name, replacements)
        })
        .chain(bad_deletions)
        .map(|(name, replacements)| (name, poll("c1", "c2", replacements)))
        .chain([("schema", wrong_schema)])
        .map(|(name, page)| (name, SourcePage::Poll(page)));
    assert_invalid!(mirror, writer, pending, polls);

    let largest = item(&format!("ALICE:bif:{}", i64::MAX), "title", i64::MAX as u64);
    let page = poll("c1", "c2", vec![Replacement::Upsert(largest.clone())]);
    writer.accept(&pending, SourcePage::Poll(page)).unwrap();
    assert_eq!(mirror.read().items, [largest]);
}

/// The panic of a source whose script has run out.
const NO_RESPONSE: &str = "the source has no response";

/// Replies from a script while proving the mirror is neither locked nor hidden.
struct ScriptedSource {
    mirror: PathBuf,
    pages: VecDeque<Result<SourcePage, &'static str>>,
    readable: bool,
    /// SQL run during the next call, once the request is already persisted.
    inject: Option<&'static str>,
}

impl ScriptedSource {
    fn next(&mut self) -> Result<SourcePage, &'static str> {
        let other = Connection::open(&self.mirror).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        other
            .execute_batch("BEGIN IMMEDIATE; ROLLBACK")
            .expect("no write transaction may span a source call");
        match read(&self.mirror) {
            Ok(_) => assert!(self.readable),
            Err(MirrorError::BootstrapRequired) => assert!(!self.readable),
            Err(error) => panic!("{error:?}"),
        }
        if let Some(sql) = self.inject.take() {
            other.execute_batch(sql).unwrap();
        }
        self.pages
            .pop_front()
            .unwrap_or_else(|| panic_any(NO_RESPONSE))
    }
}

impl SyncSource for ScriptedSource {
    type Error = &'static str;

    fn scan(
        &mut self,
        project: &ProjectId,
        _cursor: Option<&OpaqueToken>,
        _limit: PageSize,
    ) -> Result<ScanPage, Self::Error> {
        assert_eq!(project, &v2_mirror_support::project());
        match self.next()? {
            SourcePage::Scan(page) => Ok(page),
            page => panic!("mirror scanned instead of polling for {page:?}"),
        }
    }

    fn poll(
        &mut self,
        project: &ProjectId,
        _checkpoint: &OpaqueToken,
        _limit: PageSize,
    ) -> Result<PollPage, Self::Error> {
        assert_eq!(project, &v2_mirror_support::project());
        match self.next()? {
            SourcePage::Poll(page) => Ok(page),
            page => panic!("mirror polled instead of scanning for {page:?}"),
        }
    }
}

#[test]
fn source_runs_without_a_write_transaction() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    writer.begin_bootstrap().unwrap();
    let mut source = ScriptedSource {
        mirror: mirror.path.clone(),
        pages: VecDeque::from([
            Ok(SourcePage::Scan(scan(vec![item(A, "a", 1)], None, "s"))),
            Ok(SourcePage::Poll(poll("s", "c1", vec![]))),
            Ok(SourcePage::Poll(poll("c1", "c2", vec![upsert(A, "b", 2)]))),
        ]),
        readable: false,
        inject: None,
    };
    for expected in [Acceptance::Advanced, Acceptance::Published] {
        assert_eq!(writer.step(&mut source, limit(100)).unwrap(), expected);
    }
    source.readable = true;
    let accepted = writer.step(&mut source, limit(100)).unwrap();
    assert_eq!(accepted, Acceptance::CaughtUp);
    assert!(source.pages.is_empty());
    assert_eq!(mirror.read().items, [item(A, "b", 2)]);
}

#[test]
fn step_releases_its_request_after_a_source_error_or_rejected_page() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![item(A, "a", 1)], "c1");
    let before = mirror.read();
    let mut source = ScriptedSource {
        mirror: mirror.path.clone(),
        pages: VecDeque::from([
            Err("offline"),
            Ok(SourcePage::Poll(poll("wrong", "c2", vec![]))),
            Ok(SourcePage::Poll(poll("c1", "c2", vec![upsert(A, "x", 1)]))),
            Ok(SourcePage::Poll(poll("c1", "c2", vec![]))),
        ]),
        readable: true,
        inject: None,
    };
    assert!(matches!(
        writer.step(&mut source, limit(100)),
        Err(StepError::Source("offline"))
    ));
    assert!(matches!(
        writer.step(&mut source, limit(100)),
        Err(StepError::Mirror(MirrorError::InvalidPage(_)))
    ));
    assert!(matches!(
        writer.step(&mut source, limit(100)),
        Err(StepError::Mirror(MirrorError::RevisionConflict(_)))
    ));
    assert_eq!(mirror.read(), before);
    let accepted = writer.step(&mut source, limit(100)).unwrap();
    assert_eq!(accepted, Acceptance::CaughtUp);
}

/// Fails every page and every release of a request, each with its own message.
const BLOCK_WRITES: &str = "
    CREATE TRIGGER block_page BEFORE UPDATE ON baselines
      BEGIN SELECT RAISE(ABORT, 'page blocked'); END;
    CREATE TRIGGER block_release BEFORE UPDATE ON mirror_state
      BEGIN SELECT RAISE(ABORT, 'release blocked'); END;";
const UNBLOCK_WRITES: &str = "DROP TRIGGER block_page; DROP TRIGGER block_release";

/// A published mirror whose last step failed and could not release its request.
/// Writes are still blocked, and `retry` is the source's next response.
fn step_with_failed_cleanup(
    response: Result<SourcePage, &'static str>,
    retry: SourcePage,
) -> (MirrorFile, MirrorWriter, ScriptedSource) {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![item(A, "old", 1)], "c1");
    let before = mirror.read();
    let mut source = ScriptedSource {
        mirror: mirror.path.clone(),
        pages: VecDeque::from([response.clone(), Ok(retry)]),
        readable: true,
        inject: Some(BLOCK_WRITES),
    };
    let error = writer.step(&mut source, limit(100)).unwrap_err();
    match response {
        Err(reason) => assert!(
            matches!(error, StepError::Source(actual) if actual == reason),
            "{error:?}"
        ),
        Ok(_) => assert!(
            matches!(&error, StepError::Mirror(MirrorError::Sqlite(cause))
                if cause.to_string().contains("page blocked")),
            "the first failure must be reported: {error:?}"
        ),
    }
    assert_eq!(mirror.read(), before);
    (mirror, writer, source)
}

fn blocked_responses() -> [Result<SourcePage, &'static str>; 2] {
    let page = poll("c1", "c2", vec![upsert(A, "new", 2)]);
    [Ok(SourcePage::Poll(page)), Err("offline")]
}

/// A request the caller holds must survive every refused operation.
fn assert_caller_request_is_protected(writer: &mut MirrorWriter, source: &mut ScriptedSource) {
    let pending = writer.begin_request(limit(100)).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            writer.step(source, limit(100)),
            Err(StepError::Mirror(MirrorError::RequestActive))
        ));
        assert!(matches!(
            writer.begin_bootstrap(),
            Err(MirrorError::RequestActive)
        ));
    }
    let page = SourcePage::Poll(poll("c2", "c3", vec![]));
    let accepted = writer.accept(&pending, page).unwrap();
    assert_eq!(accepted, Acceptance::CaughtUp);
}

#[test]
fn step_recovers_after_a_failed_step_could_not_release_its_request() {
    for response in blocked_responses() {
        let retry = SourcePage::Poll(poll("c1", "c2", vec![upsert(A, "new", 2)]));
        let (mirror, mut writer, mut source) = step_with_failed_cleanup(response, retry);
        let before = mirror.read();
        // Failed retries must not forget the request that still needs releasing.
        for _ in 0..2 {
            assert!(writer.step(&mut source, limit(100)).is_err());
            assert_eq!(mirror.read(), before);
        }
        assert_eq!(source.pages.len(), 1);

        execute(&mirror.path, UNBLOCK_WRITES);
        let accepted = writer.step(&mut source, limit(100)).unwrap();
        assert_eq!(accepted, Acceptance::CaughtUp);
        assert!(source.pages.is_empty(), "the source was asked again");
        let after = mirror.read();
        assert_eq!(after.identity, before.identity);
        assert_eq!(after.checkpoint, token("c2"));
        assert_eq!(after.items, [item(A, "new", 2)]);
        assert_caller_request_is_protected(&mut writer, &mut source);
    }
}

#[test]
fn begin_bootstrap_recovers_after_a_failed_step_could_not_release_its_request() {
    for response in blocked_responses() {
        let rebuilt = SourcePage::Scan(scan(vec![item(B, "rebuilt", 1)], None, "s2"));
        let (mirror, mut writer, mut source) = step_with_failed_cleanup(response, rebuilt);
        let before = mirror.read();
        for _ in 0..2 {
            assert!(writer.begin_bootstrap().is_err());
            assert_eq!(mirror.read(), before);
        }

        execute(&mirror.path, UNBLOCK_WRITES);
        writer.begin_bootstrap().unwrap();
        assert_eq!(mirror.read(), before);
        let accepted = writer.step(&mut source, limit(100)).unwrap();
        assert_eq!(accepted, Acceptance::Advanced);
        let accepted = deliver_poll(&mut writer, poll("s2", "c2", vec![])).unwrap();
        assert_eq!(accepted, Acceptance::Published);
        assert_eq!(mirror.read().items, [item(B, "rebuilt", 1)]);
        assert_caller_request_is_protected(&mut writer, &mut source);
    }
}

#[test]
fn step_and_begin_bootstrap_leave_a_callers_request_active() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![], "c2");
    let mut source = ScriptedSource {
        mirror: mirror.path.clone(),
        pages: VecDeque::new(),
        readable: true,
        inject: None,
    };
    assert_caller_request_is_protected(&mut writer, &mut source);
}

/// What happens to the baseline while a source is being called.
#[derive(Clone, Copy, Debug)]
enum Change {
    Nothing,
    Deleted,
    CursorMoved,
}

/// Steps that end without applying a page: `None` is a source that panics.
fn unapplied_steps() -> Vec<(Change, Option<Result<SourcePage, &'static str>>)> {
    let page = || SourcePage::Poll(poll("c1", "late", vec![upsert(A, "late", 2)]));
    let mut steps = vec![(Change::Nothing, None)];
    for change in [Change::Deleted, Change::CursorMoved] {
        steps.extend([
            (change, Some(Ok(page()))),
            (change, Some(Err("offline"))),
            (change, None),
        ]);
    }
    steps
}

/// A published mirror after one such step, whose source has no response left.
fn unapplied_step(
    change: Change,
    response: Option<Result<SourcePage, &'static str>>,
) -> (MirrorFile, MirrorWriter, ScriptedSource) {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![item(A, "old", 1)], "c1");
    let mut source = ScriptedSource {
        mirror: mirror.path.clone(),
        pages: response.clone().into_iter().collect(),
        readable: true,
        inject: match change {
            Change::Nothing => None,
            Change::Deleted => Some("DELETE FROM baselines"),
            Change::CursorMoved => Some("UPDATE baselines SET cursor = 'moved'"),
        },
    };
    let result = catch_unwind(AssertUnwindSafe(|| writer.step(&mut source, limit(100))));
    match response {
        Some(Ok(_)) => assert!(
            matches!(result, Ok(Ok(Acceptance::Discarded))),
            "{change:?}"
        ),
        Some(Err(reason)) => assert!(
            matches!(result, Ok(Err(StepError::Source(actual))) if actual == reason),
            "{change:?}"
        ),
        None => {
            let panic = result.expect_err("the source's panic must reach the caller");
            assert_eq!(panic.downcast_ref(), Some(&NO_RESPONSE));
        }
    }
    (mirror, writer, source)
}

#[test]
fn step_reports_the_real_state_after_a_step_that_applied_nothing() {
    for (change, response) in unapplied_steps() {
        let name = format!("{change:?}, {response:?}");
        let (mirror, mut writer, mut source) = unapplied_step(change, response);
        let checkpoint = match change {
            Change::Nothing => "c1",
            Change::CursorMoved => "moved",
            Change::Deleted => {
                for _ in 0..2 {
                    let result = writer.step(&mut source, limit(100));
                    assert!(
                        matches!(
                            result,
                            Err(StepError::Mirror(MirrorError::BootstrapRequired))
                        ),
                        "{name}: {result:?}"
                    );
                }
                continue;
            }
        };
        let page = poll(checkpoint, "c2", vec![upsert(A, "new", 2)]);
        source.pages.push_back(Ok(SourcePage::Poll(page)));
        let result = writer.step(&mut source, limit(100));
        assert!(
            matches!(result, Ok(Acceptance::CaughtUp)),
            "{name}: {result:?}"
        );
        assert_eq!(mirror.read().items, [item(A, "new", 2)], "{name}");
        assert_caller_request_is_protected(&mut writer, &mut source);
    }
}

#[test]
fn begin_bootstrap_succeeds_after_a_step_that_applied_nothing() {
    for (change, response) in unapplied_steps() {
        let name = format!("{change:?}, {response:?}");
        let (mirror, mut writer, mut source) = unapplied_step(change, response);
        let result = writer.begin_bootstrap();
        assert!(result.is_ok(), "{name}: {result:?}");
        source.readable = !matches!(change, Change::Deleted);
        let page = scan(vec![item(B, "rebuilt", 1)], None, "s2");
        source.pages.push_back(Ok(SourcePage::Scan(page)));
        let accepted = writer.step(&mut source, limit(100)).unwrap();
        assert_eq!(accepted, Acceptance::Advanced, "{name}");
        let accepted = deliver_poll(&mut writer, poll("s2", "c2", vec![])).unwrap();
        assert_eq!(accepted, Acceptance::Published, "{name}");
        assert_eq!(mirror.read().items, [item(B, "rebuilt", 1)], "{name}");
        assert_caller_request_is_protected(&mut writer, &mut source);
    }
}

/// The real server storage calls and writers, consumed as wire JSON.
struct LedgerSource {
    ledger: Connection,
}

fn read_authorization() -> AuthorizationRequest<'static> {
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

impl SyncSource for LedgerSource {
    type Error = String;

    fn scan(
        &mut self,
        project: &ProjectId,
        cursor: Option<&OpaqueToken>,
        limit: PageSize,
    ) -> Result<ScanPage, String> {
        let cursor = cursor.map(OpaqueToken::as_str);
        let batch = scan_sync_page(&self.ledger, &read_authorization(), project, cursor, limit)
            .map_err(|error| format!("{error:?}"))?;
        let mut json = vec![];
        write_sync_scan(&mut json, &batch, ResponseBudget::default())
            .map_err(|error| format!("{error:?}"))?;
        Ok(parse_scan(&serde_json::from_slice(&json).unwrap()))
    }

    fn poll(
        &mut self,
        project: &ProjectId,
        checkpoint: &OpaqueToken,
        limit: PageSize,
    ) -> Result<PollPage, String> {
        let batch = hydrate_sync_window(
            &self.ledger,
            &read_authorization(),
            project,
            checkpoint.as_str(),
            limit,
            limit,
        )
        .map_err(|error| format!("{error:?}"))?;
        let mut json = vec![];
        write_sync_poll(&mut json, &batch, ResponseBudget::default())
            .map_err(|error| format!("{error:?}"))?;
        let envelope: Value = serde_json::from_slice(&json).unwrap();
        let result = &envelope["result"];
        Ok(PollPage {
            schema_version: envelope["schema_version"].as_u64().unwrap() as u32,
            source_checkpoint: token(result["source_checkpoint"].as_str().unwrap()),
            high_water: result["high_water"].as_i64().unwrap(),
            through: result["through"].as_i64().unwrap(),
            complete: result["complete"].as_bool().unwrap(),
            replacements: parse_replacements(&result["replacements"]),
            next_cursor: token(result["next_cursor"].as_str().unwrap()),
        })
    }
}

fn complete_ledger_read(ledger: &Connection) -> Vec<ItemSummary> {
    ledger
        .prepare(
            "SELECT item_id, title, status, priority, assignee, revision
             FROM items WHERE project_id = 'bif' ORDER BY requester, sequence",
        )
        .unwrap()
        .query_map([], |row| {
            Ok(summary(
                &row.get::<_, String>(0)?,
                &row.get::<_, String>(1)?,
                &row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?.as_deref(),
                row.get::<_, Option<String>>(4)?.as_deref(),
                row.get::<_, i64>(5)? as u64,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn ledger_source_matches_a_complete_database_read_after_quiescence() {
    use maintenance_support::capture as capture_alice;
    use mutation_journal_support::{
        capture_support::capture as capture_davis, compound, mutate, request,
    };
    let fixture = maintenance_support::Fixture::new();
    let mut ledger = storage::open(&fixture.store).unwrap();
    let generation =
        storage::journal::Generation::parse(&maintenance_support::generation(&ledger)).unwrap();
    maintenance::activate(&fixture.store, &generation).unwrap();
    capture_davis(&mut ledger, "davis-1", "davis-1", "bif").unwrap();
    capture_davis(&mut ledger, "davis-2", "davis-2", "bif").unwrap();
    let mut source = LedgerSource { ledger };

    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    writer.begin_bootstrap().unwrap();
    for _ in 0..3 {
        let accepted = writer.step(&mut source, limit(1)).unwrap();
        assert_eq!(accepted, Acceptance::Advanced);
    }
    // ALICE is wholly behind the live scan boundary; only replay can see these.
    capture_alice(&mut source.ledger, "three", "behind the scan");
    let edit = request(&id(A), "edit-1", 1, compound());
    mutate(&mut source.ledger, edit, "edit-1", 4).unwrap();
    capture_davis(&mut source.ledger, "noise", "noise", "noise").unwrap();
    let catch_up = |writer: &mut MirrorWriter, source: &mut LedgerSource| {
        // Bounded: a consumer that never finishes must fail rather than hang.
        (0..20)
            .map(|_| writer.step(source, limit(1)).unwrap())
            .find(|accepted| *accepted != Acceptance::Advanced)
            .unwrap()
    };
    assert_eq!(catch_up(&mut writer, &mut source), Acceptance::Published);
    let complete = complete_ledger_read(&source.ledger);
    assert_eq!(complete.len(), 5);
    assert_eq!(complete[0].revision, Revision::new(2).unwrap());
    let bootstrapped = mirror.read();
    assert_eq!(bootstrapped.items, complete);

    let clear = ItemMutation {
        lifecycle: None,
        triage: Some(Triage {
            priority: TriageField::Clear,
            assignee: TriageField::Clear,
            note: None,
        }),
    };
    let edit = request(&id(A), "edit-2", 2, clear);
    mutate(&mut source.ledger, edit, "edit-2", 2).unwrap();
    let edit = request(&id(B), "edit-3", 1, compound());
    mutate(&mut source.ledger, edit, "edit-3", 4).unwrap();
    drop(writer);
    let mut writer = mirror.writer();
    assert_eq!(catch_up(&mut writer, &mut source), Acceptance::CaughtUp);
    let polled = mirror.read();
    assert_eq!(polled.items, complete_ledger_read(&source.ledger));
    assert_eq!(polled.items[0].priority, None);
    assert_eq!(polled.identity, bootstrapped.identity);
    assert_ne!(polled.checkpoint, bootstrapped.checkpoint);
}
