//! Mirror file safety, corruption, rollback, and in-process ownership.
#![cfg(unix)]

#[allow(dead_code)]
mod v2_mirror_support;

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

use bif::{
    domain::ProjectId,
    mirror::{
        Acceptance, MIRROR_APPLICATION_ID, MIRROR_SCHEMA_VERSION, MirrorError, MirrorReader,
        MirrorWriter, SourcePage,
    },
    storage,
};
use rusqlite::Connection;
use v2_mirror_support::*;

/// Names and bytes. Only call this while no SQLite connection to them is open:
/// closing a plain descriptor drops the process's POSIX locks on the file.
fn listing(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, fs::read(entry.path()).unwrap())
        })
        .collect()
}

fn open_errors(path: &Path) -> [MirrorError; 2] {
    [
        MirrorWriter::open(path, &project()).unwrap_err(),
        MirrorReader::open(path, &project()).unwrap_err(),
    ]
}

#[test]
fn ledger_and_foreign_files_are_refused_untouched() {
    let ledger = |path: &Path| {
        drop(storage::open(path).unwrap());
    };
    // A crashed ledger still owns its WAL; recovering it would be a write.
    let crashed_ledger = |path: &Path| {
        let live = tempfile::tempdir().unwrap();
        let source = live.path().join("bif.sqlite");
        let connection = storage::open(&source).unwrap();
        connection
            .execute_batch("CREATE TABLE extra (value TEXT)")
            .unwrap();
        fs::copy(&source, path).unwrap();
        fs::copy(live.path().join("bif.sqlite-wal"), wal(path)).unwrap();
        drop(connection);
        assert!(fs::metadata(wal(path)).unwrap().len() > 0);
    };
    let foreign = |path: &Path| {
        execute(
            path,
            "PRAGMA application_id = 7; PRAGMA user_version = 1; CREATE TABLE t (x)",
        );
    };
    let text = |path: &Path| fs::write(path, "not a database\n".repeat(100)).unwrap();
    let empty = |path: &Path| fs::write(path, "").unwrap();
    type Create<'a> = &'a dyn Fn(&Path);
    let cases: [(&str, Create); 5] = [
        ("ledger", &ledger),
        ("crashed ledger", &crashed_ledger),
        ("foreign", &foreign),
        ("text", &text),
        ("empty", &empty),
    ];
    for (name, create) in cases {
        let file = MirrorFile::new();
        create(&file.path);
        let before = listing(file.directory.path());
        for error in open_errors(&file.path) {
            let refused = match name {
                "text" | "empty" => {
                    matches!(error, MirrorError::NotAMirror | MirrorError::Corrupt(_))
                }
                _ => matches!(error, MirrorError::NotAMirror),
            };
            assert!(refused, "{name}: {error:?}");
        }
        assert!(listing(file.directory.path()) == before, "{name} changed");
    }
}

fn wal(path: &Path) -> std::path::PathBuf {
    path.with_file_name(format!(
        "{}-wal",
        path.file_name().unwrap().to_str().unwrap()
    ))
}

#[test]
fn symlink_hard_link_sidecar_name_and_orphan_sidecar_are_refused() {
    let assert_invalid = |path: &Path| {
        let error = MirrorWriter::open(path, &project()).unwrap_err();
        assert!(matches!(error, MirrorError::InvalidPath(_)), "{error:?}");
    };
    let mirror = MirrorFile::new();
    drop(mirror.writer());
    let directory = mirror.directory.path();

    let alias = directory.join("alias.sqlite");
    symlink(&mirror.path, &alias).unwrap();
    assert_invalid(&alias);
    assert!(MirrorReader::open(&alias, &project()).is_err());
    fs::remove_file(&alias).unwrap();

    // Two names for one database would give it two different lock files.
    fs::hard_link(&mirror.path, &alias).unwrap();
    assert_invalid(&alias);
    assert_invalid(&mirror.path);
    fs::remove_file(&alias).unwrap();
    drop(mirror.writer());

    let target = directory.join("target");
    fs::write(&target, "").unwrap();
    symlink(&target, wal(&mirror.path)).unwrap();
    assert_invalid(&mirror.path);
    fs::remove_file(wal(&mirror.path)).unwrap();
    assert_invalid(directory);

    let empty = tempfile::tempdir().unwrap();
    for name in [
        "bif.sqlite-wal",
        "bif.sqlite-shm",
        "bif.sqlite-journal",
        "mirror.lock",
    ] {
        assert_invalid(&empty.path().join(name));
    }
    assert!(listing(empty.path()).is_empty());

    fs::write(empty.path().join("absent.sqlite-wal"), "orphan").unwrap();
    let before = listing(empty.path());
    assert_invalid(&empty.path().join("absent.sqlite"));
    assert_eq!(listing(empty.path()), before);
}

#[test]
fn new_files_are_private_and_missing_parent_is_not_created() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![item(A, "private", 1)], "c1");
    let names: Vec<String> = fs::read_dir(mirror.directory.path())
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{:?}", entry.file_name());
            entry.file_name().into_string().unwrap()
        })
        .collect();
    for name in &names {
        assert!(
            [
                "mirror.sqlite",
                "mirror.sqlite.lock",
                "mirror.sqlite-wal",
                "mirror.sqlite-shm"
            ]
            .contains(&name.as_str()),
            "unexpected leftover {name}"
        );
    }
    assert!(names.contains(&"mirror.sqlite.lock".to_owned()));
    let connection = Connection::open(&mirror.path).unwrap();
    let pragma = |name: &str| {
        connection
            .query_row(&format!("PRAGMA {name}"), [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(pragma("application_id"), i64::from(MIRROR_APPLICATION_ID));
    assert_eq!(pragma("user_version"), MIRROR_SCHEMA_VERSION);

    // A symlinked parent is ordinary on macOS and names the same mirror.
    let links = tempfile::tempdir().unwrap();
    let parent = links.path().join("parent");
    symlink(mirror.directory.path(), &parent).unwrap();
    assert!(matches!(
        MirrorWriter::open(parent.join("mirror.sqlite"), &project()),
        Err(MirrorError::OwnerActive)
    ));

    let missing = mirror.directory.path().join("missing");
    for error in open_errors(&missing.join("mirror.sqlite")) {
        assert!(
            matches!(error, MirrorError::Io(_) | MirrorError::InvalidPath(_)),
            "{error:?}"
        );
    }
    assert!(!missing.exists());
}

#[test]
fn reader_never_creates_a_mirror() {
    let mirror = MirrorFile::new();
    assert!(MirrorReader::open(&mirror.path, &project()).is_err());
    assert!(listing(mirror.directory.path()).is_empty());
    drop(mirror.writer());
    assert!(matches!(
        read(&mirror.path),
        Err(MirrorError::BootstrapRequired)
    ));
}

#[test]
fn wrong_project_and_newer_version_are_refused() {
    let mirror = MirrorFile::new();
    bootstrap(&mut mirror.writer(), vec![item(A, "kept", 1)], "c1");
    let before = dump(&mirror.path);
    let other = ProjectId::new("other").unwrap();
    assert!(matches!(
        MirrorWriter::open(&mirror.path, &other),
        Err(MirrorError::ProjectMismatch)
    ));
    assert!(matches!(
        MirrorReader::open(&mirror.path, &other),
        Err(MirrorError::ProjectMismatch)
    ));
    let newer = MIRROR_SCHEMA_VERSION + 1;
    execute(&mirror.path, &format!("PRAGMA user_version = {newer}"));
    for error in open_errors(&mirror.path) {
        assert!(
            matches!(error, MirrorError::UnsupportedVersion(version) if version == newer),
            "{error:?}"
        );
    }
    assert_eq!(dump(&mirror.path), before);
}

#[test]
fn lost_records_or_completeness_with_surviving_cursor_require_bootstrap() {
    for loss in [
        "DELETE FROM records",
        "DELETE FROM records WHERE sequence = 1",
        // Losing a tombstone would silently permit resurrection.
        "DELETE FROM records WHERE deleted = 1",
        "UPDATE baselines SET phase = 'catching_up'",
    ] {
        let mirror = MirrorFile::new();
        let mut writer = mirror.writer();
        bootstrap(&mut writer, vec![item(A, "a", 1), item(B, "b", 1)], "c1");
        deliver_poll(&mut writer, poll("c1", "c2", vec![tombstone(C, 1)])).unwrap();
        execute(&mirror.path, loss);
        for _ in 0..2 {
            assert!(
                matches!(read(&mirror.path), Err(MirrorError::BootstrapRequired)),
                "{loss}"
            );
            assert!(
                matches!(
                    writer.begin_request(limit(100)),
                    Err(MirrorError::BootstrapRequired)
                ),
                "{loss}"
            );
            let cursor: String = Connection::open(&mirror.path)
                .unwrap()
                .query_row("SELECT cursor FROM baselines", [], |row| row.get(0))
                .unwrap();
            assert_eq!(cursor, "c2", "{loss}");
            drop(writer);
            writer = mirror.writer();
        }
        bootstrap(&mut writer, vec![item(A, "recovered", 1)], "c3");
        assert_eq!(mirror.read().items, [item(A, "recovered", 1)], "{loss}");
    }
}

#[test]
fn undecodable_rows_are_corrupt_not_served() {
    for damage in [
        "UPDATE records SET status = 'bogus'",
        "UPDATE records SET priority = 'P9'",
        "UPDATE records SET assignee = '---'",
        "UPDATE records SET requester = '---'",
        "UPDATE records SET title = CAST(x'ff' AS TEXT)",
        "UPDATE baselines SET cursor = ''",
    ] {
        let mirror = MirrorFile::new();
        bootstrap(&mut mirror.writer(), vec![item(A, "a", 1)], "c1");
        execute(&mirror.path, damage);
        let result = read(&mirror.path);
        assert!(
            matches!(result, Err(MirrorError::Corrupt(_))),
            "{damage}: {result:?}"
        );
    }

    // Damaged pages behind a still-valid header.
    let mirror = MirrorFile::new();
    bootstrap(&mut mirror.writer(), vec![item(A, "a", 1)], "c1");
    let mut bytes = fs::read(&mirror.path).unwrap();
    assert!(bytes.len() > 8192, "the closed mirror was checkpointed");
    bytes[4096..].fill(0xff);
    fs::write(&mirror.path, bytes).unwrap();
    let result = read(&mirror.path);
    assert!(matches!(result, Err(MirrorError::Corrupt(_))), "{result:?}");
}

#[test]
fn failed_checkpoint_update_rolls_back_all_records() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(
        &mut writer,
        vec![item(A, "old", 1), item(B, "old", 1)],
        "c1",
    );
    let pending = writer.begin_request(limit(100)).unwrap();
    execute(
        &mirror.path,
        "CREATE TRIGGER fail_update BEFORE UPDATE ON baselines
           BEGIN SELECT RAISE(ABORT, 'injected'); END;
         CREATE TRIGGER fail_insert BEFORE INSERT ON baselines
           BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );
    let before = dump(&mirror.path);
    let page = || {
        SourcePage::Poll(poll(
            "c1",
            "c2",
            vec![upsert(A, "new", 2), tombstone(B, 2), upsert(C, "new", 1)],
        ))
    };
    let result = writer.accept(&pending, page());
    assert!(matches!(result, Err(MirrorError::Sqlite(_))), "{result:?}");
    assert_eq!(dump(&mirror.path), before);

    execute(
        &mirror.path,
        "DROP TRIGGER fail_update; DROP TRIGGER fail_insert",
    );
    let accepted = writer.accept(&pending, page()).unwrap();
    assert_eq!(accepted, Acceptance::CaughtUp);
    let after = mirror.read();
    assert_eq!(after.checkpoint, token("c2"));
    assert_eq!(after.items, [item(A, "new", 2), item(C, "new", 1)]);
}

#[test]
fn second_handle_in_process_is_refused() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![], "c1");
    let pending = writer.begin_request(limit(100)).unwrap();
    // Twice: a refused open must not release the first handle's lock.
    for _ in 0..2 {
        assert!(matches!(
            MirrorWriter::open(&mirror.path, &project()),
            Err(MirrorError::OwnerActive)
        ));
    }
    let page = SourcePage::Poll(poll("c1", "c2", vec![]));
    let accepted = writer.accept(&pending, page).unwrap();
    assert_eq!(accepted, Acceptance::CaughtUp);
    drop(writer);
    drop(mirror.writer());
}

#[test]
fn replaced_lock_file_loses_ownership() {
    let mirror = MirrorFile::new();
    let mut first = mirror.writer();
    bootstrap(&mut first, vec![item(A, "kept", 1)], "c1");
    let pending = first.begin_request(limit(100)).unwrap();
    let before = mirror.read();
    let lock = mirror.directory.path().join("mirror.sqlite.lock");
    fs::rename(&lock, mirror.directory.path().join("moved")).unwrap();

    let page = || SourcePage::Poll(poll("c1", "c2", vec![upsert(A, "late", 2)]));
    assert!(matches!(
        first.accept(&pending, page()),
        Err(MirrorError::OwnershipLost)
    ));
    // A second owner takes the recreated lock; the first must stay locked out.
    let mut second = mirror.writer();
    assert!(matches!(
        first.accept(&pending, page()),
        Err(MirrorError::OwnershipLost)
    ));
    assert!(matches!(
        first.begin_request(limit(100)),
        Err(MirrorError::OwnershipLost)
    ));
    assert!(matches!(
        first.begin_bootstrap(),
        Err(MirrorError::OwnershipLost)
    ));
    assert_eq!(mirror.read(), before);
    let accepted = deliver_poll(&mut second, poll("c1", "c2", vec![])).unwrap();
    assert_eq!(accepted, Acceptance::CaughtUp);
}

#[test]
fn replaced_database_file_loses_ownership() {
    let mirror = MirrorFile::new();
    let mut writer = mirror.writer();
    bootstrap(&mut writer, vec![], "c1");
    let pending = writer.begin_request(limit(100)).unwrap();
    fs::rename(&mirror.path, mirror.directory.path().join("moved")).unwrap();
    fs::write(&mirror.path, "replacement").unwrap();
    let page = SourcePage::Poll(poll("c1", "c2", vec![]));
    assert!(matches!(
        writer.accept(&pending, page),
        Err(MirrorError::OwnershipLost)
    ));
    assert_eq!(fs::read(&mirror.path).unwrap(), b"replacement");
}
