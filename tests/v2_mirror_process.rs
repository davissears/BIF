//! Deterministic process-crash and cross-process ownership evidence, NOT
//! power-loss proof. The mirror's connection is private, so a child installs its
//! COMMIT trace through SQLite's auto-extension; production has no hooks.
#![cfg(unix)]

#[allow(dead_code)]
mod v2_mirror_support;

use std::{
    cell::RefCell,
    ffi::{c_char, c_int},
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use bif::mirror::{Acceptance, Baseline, MirrorError, MirrorWriter, SourcePage};
use rusqlite::{
    Connection, ErrorCode, OpenFlags,
    auto_extension::{init_auto_extension, register_auto_extension},
    ffi,
    trace::{TraceEvent, TraceEventCodes},
};
use v2_mirror_support::*;

const READY: &str = "MIRROR_CONTROL:";
const ESCAPED: &str = "MIRROR_RESPONSE_DELIVERED";

#[derive(Default)]
struct Control {
    after_commit: bool,
    in_transaction: bool,
    checkpoint_written: bool,
}
thread_local! {
    static CONTROL: RefCell<Option<Control>> = const { RefCell::new(None) };
}

/// Tell the parent where this child stopped, then wait to be killed.
fn block(point: &str) {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "\n{READY}{point}").unwrap();
    stdout.flush().unwrap();
    drop(stdout);
    let _ = std::io::stdin().read(&mut [0]);
}

/// Stop at the COMMIT of the transaction that wrote `baselines`: `Stmt` fires
/// before SQLite executes it, `Profile` once it has completed. Unrelated
/// transactions pass through. Never reenter SQLite here.
fn trace(event: TraceEvent<'_>) {
    CONTROL.with_borrow_mut(|slot| {
        let Some(control) = slot.as_mut() else {
            return;
        };
        let word = |sql: &str| {
            let first = sql.split_whitespace().next().unwrap_or_default();
            first.trim_end_matches(';').to_ascii_uppercase()
        };
        match event {
            TraceEvent::Stmt(statement, _) => {
                let sql = statement.sql();
                match word(&sql).as_str() {
                    "BEGIN" => {
                        control.in_transaction = true;
                        control.checkpoint_written = false;
                    }
                    "INSERT" | "UPDATE" | "DELETE" | "REPLACE"
                        if control.in_transaction && sql.contains("baselines") =>
                    {
                        control.checkpoint_written = true;
                    }
                    "COMMIT" if control.checkpoint_written && !control.after_commit => {
                        block("before");
                    }
                    _ => {}
                }
            }
            TraceEvent::Profile(statement, _)
                if control.checkpoint_written
                    && control.after_commit
                    && word(&statement.sql()) == "COMMIT" =>
            {
                block("after");
            }
            _ => {}
        }
    });
}

unsafe extern "C" fn trace_new_connection(
    db: *mut ffi::sqlite3,
    error: *mut *mut c_char,
    _: *const ffi::sqlite3_api_routines,
) -> c_int {
    // SAFETY: SQLite supplies a live handle; the closure neither opens nor
    // closes a database and leaves the extension list alone.
    unsafe {
        init_auto_extension(db, error, |connection| {
            connection.trace_v2(TraceEventCodes::all(), Some(trace));
            Ok(())
        })
    }
}

fn arm(after_commit: bool) {
    CONTROL.set(Some(Control {
        after_commit,
        ..Control::default()
    }));
}

/// The page each scenario's child delivers, reused by the parent's retry.
fn page(scenario: &str) -> SourcePage {
    match scenario {
        "poll" => SourcePage::Poll(poll(
            "c1",
            "c2",
            vec![upsert(A, "new", 2), tombstone(B, 2), upsert(C, "new", 1)],
        )),
        "scan" => SourcePage::Scan(scan(vec![item(D, "rebuilt", 1)], None, "s2")),
        "publish" => SourcePage::Poll(poll("s2", "c2", vec![upsert(E, "replayed", 1)])),
        other => panic!("unknown scenario {other}"),
    }
}

#[test]
#[ignore = "child harness: invoked explicitly by the process tests"]
fn process_mirror_child() {
    let path = std::env::var_os("BIF_MIRROR_CHILD_DATABASE").unwrap();
    let scenario = std::env::var("BIF_MIRROR_CHILD_SCENARIO").unwrap();
    let after = std::env::var_os("BIF_MIRROR_CHILD_AFTER").is_some();
    // SAFETY: registered once, before this process opens any database.
    unsafe { register_auto_extension(trace_new_connection) }.unwrap();
    match scenario.as_str() {
        "plain" => {
            let mut connection = Connection::open(path).unwrap();
            arm(after);
            // Neither a read nor an unrelated write is the boundary.
            connection
                .execute_batch("BEGIN; SELECT * FROM baselines; COMMIT")
                .unwrap();
            let transaction = connection.transaction().unwrap();
            transaction
                .execute("INSERT INTO records VALUES (1)", [])
                .unwrap();
            transaction.commit().unwrap();
            let transaction = connection.transaction().unwrap();
            transaction
                .execute("INSERT INTO records VALUES (2)", [])
                .unwrap();
            transaction
                .execute("UPDATE baselines SET cursor = 'new'", [])
                .unwrap();
            transaction.commit().unwrap();
        }
        "own" => {
            let mut writer = MirrorWriter::open(path, &project()).unwrap();
            let _pending = writer.begin_request(limit(100)).unwrap();
            block("own");
        }
        scenario => {
            let mut writer = MirrorWriter::open(path, &project()).unwrap();
            let pending = writer.begin_request(limit(100)).unwrap();
            arm(after);
            writer.accept(&pending, page(scenario)).unwrap();
        }
    }
    println!("\n{ESCAPED}");
    panic!("child escaped its control point");
}

/// Always kill and reap, including on assertion failure or timeout.
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run a child to its control point, observe from here, then SIGKILL it. The
/// observer must close its connections so none survives to tidy up the crash.
fn kill_child_at(path: &Path, scenario: &str, point: &str, observe: impl FnOnce()) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "process_mirror_child",
            "--ignored",
            "--nocapture",
        ])
        .env("BIF_MIRROR_CHILD_DATABASE", path)
        .env("BIF_MIRROR_CHILD_SCENARIO", scenario)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if point == "after" {
        command.env("BIF_MIRROR_CHILD_AFTER", "1");
    }
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    let output = thread::spawn(move || {
        let mut lines = vec![];
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            if let Some(point) = line.strip_prefix(READY) {
                let _ = sender.send(point.to_owned());
            }
            lines.push(line);
        }
        lines
    });
    // The timeout is only a deadlock watchdog; timing never selects the kill.
    let reached = receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("child must reach its control point");
    assert_eq!(reached, point);
    observe();
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());
    let lines = output.join().unwrap();
    assert!(!lines.iter().any(|line| line.contains(ESCAPED)));
}

/// Whether some other process holds an open write transaction.
fn write_locked(path: &Path) -> bool {
    let connection = Connection::open(path).unwrap();
    connection.busy_timeout(Duration::ZERO).unwrap();
    match connection.execute_batch("BEGIN IMMEDIATE; ROLLBACK") {
        Ok(()) => false,
        Err(error) => {
            assert_eq!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
            true
        }
    }
}

/// Kill inside the scenario's commit, proving which side of it was reached:
/// before, its write transaction is open and invisible; after, it is visible
/// although the child has not yet returned.
fn kill_at_commit(path: &Path, scenario: &str, point: &str, visible: &Baseline) {
    kill_child_at(path, scenario, point, || {
        assert_eq!(write_locked(path), point == "before");
        assert_eq!(&read(path).unwrap(), visible);
    });
    assert_eq!(&read(path).unwrap(), visible, "the crash changed nothing");
}

/// Green without the mirror: the kill points themselves are sound.
#[test]
fn commit_harness_stops_a_plain_database_on_each_side_of_commit() {
    for (point, cursor, records) in [("before", "old", 1), ("after", "new", 2)] {
        let file = MirrorFile::new();
        execute(
            &file.path,
            "PRAGMA journal_mode = WAL;
             CREATE TABLE records (value INTEGER);
             CREATE TABLE baselines (cursor TEXT);
             INSERT INTO baselines VALUES ('old')",
        );
        let assert_state = || {
            // Read-only, as a mirror reader is, including over a crashed WAL.
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
            let state: (String, i64) = Connection::open_with_flags(&file.path, flags)
                .unwrap()
                .query_row(
                    "SELECT cursor, (SELECT count(*) FROM records) FROM baselines",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(state, (cursor.to_owned(), records), "{point}");
        };
        kill_child_at(&file.path, "plain", point, || {
            assert_eq!(write_locked(&file.path), point == "before");
            assert_state();
        });
        assert_state();
        assert!(!write_locked(&file.path), "death released the lock");
    }
}

fn published() -> (MirrorFile, Baseline) {
    let mirror = MirrorFile::new();
    let items = vec![item(A, "old", 1), item(B, "old", 1)];
    bootstrap(&mut mirror.writer(), items, "c1");
    let baseline = mirror.read();
    (mirror, baseline)
}

#[test]
fn kill_before_commit_keeps_old_state_and_retry_applies() {
    let (mirror, old) = published();
    kill_at_commit(&mirror.path, "poll", "before", &old);

    let mut writer = mirror.writer();
    let pending = writer.begin_request(limit(100)).unwrap();
    expect_poll(&pending, "c1");
    let accepted = writer.accept(&pending, page("poll")).unwrap();
    assert_eq!(accepted, Acceptance::CaughtUp);
    let new = mirror.read();
    assert_eq!(new.checkpoint, token("c2"));
    assert_eq!(new.items, [item(A, "new", 2), item(C, "new", 1)]);
}

#[test]
fn kill_after_commit_keeps_new_state_and_replay_is_safe() {
    let (mirror, old) = published();
    let new = Baseline {
        checkpoint: token("c2"),
        items: vec![item(A, "new", 2), item(C, "new", 1)],
        ..old
    };
    kill_at_commit(&mirror.path, "poll", "after", &new);

    let mut writer = mirror.writer();
    let pending = writer.begin_request(limit(100)).unwrap();
    expect_poll(&pending, "c2");
    // The lost response itself no longer matches the acknowledged checkpoint.
    assert!(matches!(
        writer.accept(&pending, page("poll")),
        Err(MirrorError::InvalidPage(_))
    ));
    let SourcePage::Poll(mut replay) = page("poll") else {
        unreachable!()
    };
    replay.source_checkpoint = token("c2");
    replay.next_cursor = token("c3");
    let accepted = writer.accept(&pending, SourcePage::Poll(replay)).unwrap();
    assert_eq!(accepted, Acceptance::CaughtUp);
    let replayed = mirror.read();
    assert_eq!(replayed.checkpoint, token("c3"));
    assert_eq!(replayed.items, new.items);
}

/// Drive the interrupted rebuild to its end, starting from its replay.
fn finish_rebuild(mirror: &MirrorFile, old: &Baseline) {
    let mut writer = mirror.writer();
    let pending = writer.begin_request(limit(100)).unwrap();
    expect_poll(&pending, "s2");
    let accepted = writer.accept(&pending, page("publish")).unwrap();
    assert_eq!(accepted, Acceptance::Published);
    assert_rebuilt(&mirror.read(), old);
}

fn assert_rebuilt(new: &Baseline, old: &Baseline) {
    assert_ne!(new.identity, old.identity);
    assert_eq!(new.checkpoint, token("c2"));
    assert_eq!(new.items, [item(D, "rebuilt", 1), item(E, "replayed", 1)]);
}

#[test]
fn kill_between_staging_and_publish_keeps_old_baseline_and_resumes() {
    let (mirror, old) = published();
    mirror.writer().begin_bootstrap().unwrap();
    kill_at_commit(&mirror.path, "scan", "after", &old);
    finish_rebuild(&mirror, &old);
}

#[test]
fn kill_around_publish_exposes_only_old_or_new_baseline() {
    for point in ["before", "after"] {
        let (mirror, old) = published();
        let mut writer = mirror.writer();
        writer.begin_bootstrap().unwrap();
        deliver_scan_page(&mut writer);
        drop(writer);
        if point == "before" {
            kill_at_commit(&mirror.path, "publish", point, &old);
            finish_rebuild(&mirror, &old);
        } else {
            kill_child_at(&mirror.path, "publish", point, || {
                assert!(!write_locked(&mirror.path));
                assert_rebuilt(&mirror.read(), &old);
            });
            assert_rebuilt(&mirror.read(), &old);
            let mut writer = mirror.writer();
            expect_poll(&writer.begin_request(limit(100)).unwrap(), "c2");
        }
    }
}

fn deliver_scan_page(writer: &mut MirrorWriter) {
    let pending = writer.begin_request(limit(100)).unwrap();
    let accepted = writer.accept(&pending, page("scan")).unwrap();
    assert_eq!(accepted, Acceptance::Advanced);
}

#[test]
fn competing_process_is_refused_until_owner_dies_while_readers_continue() {
    let (mirror, old) = published();
    kill_child_at(&mirror.path, "own", "own", || {
        assert!(matches!(
            MirrorWriter::open(&mirror.path, &project()),
            Err(MirrorError::OwnerActive)
        ));
        assert_eq!(mirror.read(), old);
    });
    // The dead owner's pending request does not block its successor.
    let mut writer = mirror.writer();
    let accepted = deliver_poll(&mut writer, poll("c1", "c2", vec![])).unwrap();
    assert_eq!(accepted, Acceptance::CaughtUp);
}
