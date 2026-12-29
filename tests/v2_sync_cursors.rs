#[allow(dead_code)]
mod maintenance_support;

use bif::{
    application::{
        Actor, ActorKind, AuthorizationRequest, Command, CursorContext, CursorEncodeError,
        DecodedCursor, Execution, HistoryOrdering, HistoryPageRequest, HistoryReadKey,
        MAX_CURSOR_BYTES, ObservedExecution, ReadPageRequest, SyncCursorContext,
    },
    domain::{ItemId, ProjectId, RequesterId, Revision},
    storage::{
        self,
        journal::{Generation, JournalSnapshot, SyncCursorError, resolve_sync_cursor},
        maintenance,
    },
};
use maintenance_support::{Fixture, capture, read};
use rusqlite::Connection;
use serde_json::{Value, json};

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

struct Source {
    fixture: Fixture,
    store: String,
    generation: Generation,
    project: ProjectId,
}

impl Source {
    fn new(enabled: bool) -> Self {
        let fixture = Fixture::new();
        let connection = read(&fixture.store);
        let snapshot = JournalSnapshot::begin(&connection).unwrap();
        let store = snapshot.store_id().to_owned();
        let generation = snapshot.metadata().generation.clone();
        snapshot.finish().unwrap();
        drop(connection);
        if enabled {
            maintenance::activate(&fixture.store, &generation).unwrap();
        }
        Self {
            fixture,
            store,
            generation,
            project: ProjectId::new("bif").unwrap(),
        }
    }

    fn rejects(&self, token: &str, reason: &str) {
        let result = resolve_sync_cursor(
            &read(&self.fixture.store),
            &authorization(),
            &self.project,
            token,
        );
        let Err(SyncCursorError::InvalidCursor(error)) = result else {
            panic!("expected invalid_cursor for {reason:?}");
        };
        assert!(error.restart_required());
        assert_eq!(error.reason(), reason);
    }
}

// Construct adversarial inputs independently of the production encoder.
fn token(raw: &str) -> String {
    use std::fmt::Write;
    let mut token = String::from("bifs1.");
    for byte in raw.bytes() {
        write!(token, "{byte:02x}").unwrap();
    }
    token
}

fn checkpoint(source: &Source) -> Value {
    json!({"cursor_version":1,"kind":"sync","store_id":source.store,
        "generation":source.generation.as_str(),"project":"bif",
        "summary_schema_version":1,"through":1,"high_water":null})
}

#[test]
fn restart_recaptures_global_high_water_only_for_completed_checkpoints() {
    let source = Source::new(true);
    let other = ProjectId::new("other").unwrap();
    let context = SyncCursorContext::new(&source.store, source.generation.as_str(), &other);
    let completed = context.checkpoint(1).unwrap();
    let continuation = context.continuation(1, 2).unwrap();
    for expected in [2, 3] {
        if expected == 3 {
            capture(
                &mut storage::open(&source.fixture.store).unwrap(),
                "three",
                "third",
            );
        }
        let connection = storage::open(&source.fixture.store).unwrap();
        for (cursor, high_water) in [(&completed, expected), (&continuation, 2)] {
            let window =
                resolve_sync_cursor(&connection, &authorization(), &other, cursor).unwrap();
            assert_eq!((window.covered_through, window.high_water), (1, high_water));
        }
    }
}

#[test]
fn global_floor_is_inclusive_and_neither_position_can_be_in_the_future() {
    let source = Source::new(true);
    maintenance::prune(&source.fixture.store, &source.generation, 1).unwrap();
    let context =
        SyncCursorContext::new(&source.store, source.generation.as_str(), &source.project);
    let connection = read(&source.fixture.store);
    for cursor in [context.checkpoint(1), context.continuation(1, 2)] {
        let window = resolve_sync_cursor(
            &connection,
            &authorization(),
            &source.project,
            &cursor.unwrap(),
        )
        .unwrap();
        assert_eq!((window.covered_through, window.high_water), (1, 2));
    }
    for cursor in [context.checkpoint(0), context.continuation(0, 2)] {
        source.rejects(&cursor.unwrap(), "expired");
    }
    for cursor in [
        context.checkpoint(3),
        context.continuation(1, 3),
        context.checkpoint(i64::MAX),
    ] {
        source.rejects(&cursor.unwrap(), "future_position");
    }
}

#[test]
fn authorization_precedes_parsing_and_storage_and_identity_precedes_disabled() {
    let source = Source::new(false);
    let context =
        SyncCursorContext::new(&source.store, source.generation.as_str(), &source.project);
    let cursor = context.checkpoint(0).unwrap();
    let empty = Connection::open_in_memory().unwrap();
    let capture = AuthorizationRequest {
        command: Command::Capture,
        ..authorization()
    };
    bif::application::authorize(&capture).unwrap();
    assert!(matches!(
        resolve_sync_cursor(&empty, &capture, &source.project, &cursor),
        Err(SyncCursorError::Unauthorized)
    ));
    let mut denied = authorization();
    denied.observed_execution = ObservedExecution::Agent {
        agent_id: "untrusted",
    };
    for input in ["garbage", &cursor] {
        assert!(matches!(
            resolve_sync_cursor(&empty, &denied, &source.project, input),
            Err(SyncCursorError::Unauthorized)
        ));
    }
    assert!(matches!(
        resolve_sync_cursor(&empty, &authorization(), &source.project, &cursor),
        Err(SyncCursorError::Storage(_))
    ));
    assert!(matches!(
        resolve_sync_cursor(
            &read(&source.fixture.store),
            &authorization(),
            &source.project,
            &cursor
        ),
        Err(SyncCursorError::SyncDisabled)
    ));
    for (field, value, reason) in [
        ("store_id", json!("another-store"), "wrong_store"),
        (
            "generation",
            json!("22222222222222222222222222222222"),
            "wrong_generation",
        ),
        ("generation", Value::Null, "generation_missing"),
    ] {
        let mut body = checkpoint(&source);
        body[field] = value;
        source.rejects(&token(&body.to_string()), reason);
    }
    let mut body = checkpoint(&source);
    body.as_object_mut().unwrap().remove("generation");
    source.rejects(&token(&body.to_string()), "generation_missing");
}

#[test]
fn page_parser_rejects_sync_tokens() {
    let source = Source::new(true);
    let generation = source.generation.as_str();
    let context = SyncCursorContext::new(&source.store, generation, &source.project);
    let sync = context.checkpoint(1).unwrap();
    assert!(sync.starts_with("bifs1."));
    assert_eq!(
        DecodedCursor::parse(&sync).unwrap_err().reason(),
        "wrong_kind"
    );
}

#[test]
fn sync_resolver_rejects_history_tokens() {
    let source = Source::new(true);
    let generation = source.generation.as_str();
    let request = HistoryPageRequest {
        item_id: ItemId::new(
            RequesterId::new("ALICE").unwrap(),
            source.project.clone(),
            1,
        )
        .unwrap(),
        ordering: HistoryOrdering::RevisionThenEventIndex,
        page: ReadPageRequest::new(10, None).unwrap(),
    };
    let page = CursorContext::history(&source.store, generation, &request)
        .encode_history_key(&HistoryReadKey {
            item_revision: Revision::new(1).unwrap(),
            event_index: 0,
        })
        .unwrap();
    source.rejects(&page, "wrong_kind");
}

#[test]
fn sync_kind_scope_and_versions_have_distinct_errors() {
    let source = Source::new(true);
    for (field, value, reason) in [
        ("kind", json!("scan"), "wrong_kind"),
        ("project", json!("other"), "wrong_query"),
        ("summary_schema_version", json!(2), "unsupported_version"),
        ("cursor_version", json!(2), "unsupported_version"),
    ] {
        let mut body = checkpoint(&source);
        body[field] = value;
        source.rejects(&token(&body.to_string()), reason);
    }
}

#[test]
fn strict_bounded_envelope_requires_integer_positions_and_explicit_high_water() {
    let source = Source::new(true);
    let context =
        SyncCursorContext::new(&source.store, source.generation.as_str(), &source.project);
    assert!(context.checkpoint(-1).is_err());
    assert!(context.continuation(2, 1).is_err());
    let body = checkpoint(&source);
    let raw = body.to_string();
    resolve_sync_cursor(
        &read(&source.fixture.store),
        &authorization(),
        &source.project,
        &token(&raw),
    )
    .unwrap();
    for field in ["through", "high_water"] {
        for value in [
            json!(-1),
            json!(1.5),
            json!("1"),
            json!(true),
            json!(9223372036854775808_u64),
        ] {
            let mut invalid = body.clone();
            invalid[field] = value;
            source.rejects(&token(&invalid.to_string()), "malformed");
        }
        let mut missing = body.clone();
        missing.as_object_mut().unwrap().remove(field);
        source.rejects(&token(&missing.to_string()), "malformed");
    }
    source.rejects(
        &token(&format!("{raw}{}", " ".repeat(MAX_CURSOR_BYTES / 2))),
        "malformed",
    );
    for invalid in [
        raw.replace("\"through\":1", "\"through\":null"),
        raw.replace("\"high_water\":null", "\"high_water\":0"),
        raw.replace('{', "{\"through\":1,"),
        raw.replace('{', "{\"unknown\":1,"),
    ] {
        source.rejects(&token(&invalid), "malformed");
    }
}

#[test]
fn invalid_positions_precede_project_mismatch() {
    let source = Source::new(false);
    let mut body = checkpoint(&source);
    body["project"] = json!("other");
    body["through"] = json!(-1);
    source.rejects(&token(&body.to_string()), "malformed");
}

#[test]
fn store_precedes_project_mismatch_when_disabled() {
    let source = Source::new(false);
    let mut body = checkpoint(&source);
    body["project"] = json!("other");
    body["store_id"] = json!("another-store");
    source.rejects(&token(&body.to_string()), "wrong_store");
}

#[test]
fn generation_precedes_project_mismatch_when_disabled() {
    let source = Source::new(false);
    let mut body = checkpoint(&source);
    body["project"] = json!("other");
    body["generation"] = json!("22222222222222222222222222222222");
    source.rejects(&token(&body.to_string()), "wrong_generation");
}

#[test]
fn completed_checkpoint_can_equal_durable_high_water() {
    let source = Source::new(true);
    let context =
        SyncCursorContext::new(&source.store, source.generation.as_str(), &source.project);
    let window = resolve_sync_cursor(
        &read(&source.fixture.store),
        &authorization(),
        &source.project,
        &context.checkpoint(2).unwrap(),
    )
    .unwrap();
    assert_eq!((window.covered_through, window.high_water), (2, 2));
}

fn rejects_encoding(result: Result<String, CursorEncodeError>) {
    assert!(
        matches!(result, Err(CursorEncodeError::InvalidContext(error)) if error.reason() == "malformed")
    );
}

#[test]
fn cannot_encode_a_completed_poll_as_a_continuation() {
    let source = Source::new(true);
    let context =
        SyncCursorContext::new(&source.store, source.generation.as_str(), &source.project);
    rejects_encoding(context.continuation(1, 1));
}

#[test]
fn cannot_decode_a_completed_poll_as_a_continuation() {
    let source = Source::new(true);
    let mut body = checkpoint(&source);
    body["high_water"] = json!(1);
    source.rejects(&token(&body.to_string()), "malformed");
}

#[test]
fn cannot_encode_an_empty_store() {
    let source = Source::new(true);
    let context = SyncCursorContext::new("", source.generation.as_str(), &source.project);
    rejects_encoding(context.checkpoint(1));
}

#[test]
fn empty_store_is_malformed() {
    let source = Source::new(true);
    let mut body = checkpoint(&source);
    body["store_id"] = json!("");
    source.rejects(&token(&body.to_string()), "malformed");
}

#[test]
fn scan_requires_a_strict_boundary_and_rejects_poll_fields() {
    use bif::{application::PageSize, storage::journal::scan_sync_page};
    let source = Source::new(true);
    let db = read(&source.fixture.store);
    let scan = |raw: &str| {
        scan_sync_page(
            &db,
            &authorization(),
            &source.project,
            Some(&token(raw)),
            PageSize::new(1).unwrap(),
        )
    };
    let reject = |raw: &str, reason: &str| {
        let Err(SyncCursorError::InvalidCursor(error)) = scan(raw) else {
            panic!("expected {reason} for {raw}");
        };
        assert!(error.restart_required());
        assert_eq!(error.reason(), reason, "{raw}");
    };
    let mut body = checkpoint(&source);
    reject(&body.to_string(), "wrong_kind");
    body["kind"] = json!("scan");
    reject(&body.to_string(), "malformed");
    body["boundary"] = json!({"requester":"ALICE","sequence":1});
    let raw = body.to_string();
    scan(&raw).unwrap();
    source.rejects(&token(&raw), "wrong_kind");
    source.rejects(&token(&raw.replace("\"scan\"", "\"sync\"")), "malformed");
    reject(
        &raw.replace("\"sequence\":1", "\"sequence\":1,\"sequence\":2"),
        "malformed",
    );
    for boundary in [
        Value::Null,
        json!(["ALICE", 1]),
        json!({"requester":"ALICE","sequence":1,"extra":1}),
        json!({"requester":"alice","sequence":1}),
        json!({"requester":"!","sequence":1}),
        json!({"requester":"ALICE","sequence":0}),
        json!({"requester":"ALICE","sequence":-1}),
        json!({"requester":"ALICE","sequence":9223372036854775808_u64}),
    ] {
        let mut invalid = body.clone();
        invalid["boundary"] = boundary;
        reject(&invalid.to_string(), "malformed");
    }
    for (field, reason) in [
        ("generation", "generation_missing"),
        ("cursor_version", "malformed"),
        ("summary_schema_version", "malformed"),
        ("high_water", "malformed"),
    ] {
        let mut missing = body.clone();
        missing.as_object_mut().unwrap().remove(field);
        reject(&missing.to_string(), reason);
    }
    for (field, reason) in [
        ("high_water", "malformed"),
        ("cursor_version", "unsupported_version"),
        ("summary_schema_version", "unsupported_version"),
    ] {
        let mut invalid = body.clone();
        invalid[field] = json!(2);
        reject(&invalid.to_string(), reason);
    }
}
