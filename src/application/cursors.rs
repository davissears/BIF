//! Bounded local-only continuation parameters, not credentials or snapshots.
//!
//! Hex keeps the codec dependency-free. No MAC is needed for local pagination:
//! even a modified, valid cursor only supplies a bound SQL parameter. Every read
//! must still validate its request and re-evaluate authorization independently.

use std::{error::Error, fmt, io, marker::PhantomData};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, Visitor, value::MapAccessDeserializer},
};

use crate::domain::{ItemId, NamedView, Priority, ProjectId, RequesterId, Revision, Timestamp};

use super::{
    HistoryPageRequest, HistoryReadKey, InvalidProjectionFilters, ItemListOrdering,
    ItemProjectionPageRequest, ItemReadKey,
    read_semantics::{EffectiveItemFilters, ItemQueryFingerprintInput, ItemReadOperation},
};

/// Maximum complete encoded token size, checked before decoding or allocation.
pub use crate::limits::MAX_CURSOR_BYTES;
const PREFIX: &str = "bifc1.";
const SYNC_PREFIX: &str = "bifs1.";
// Both codecs use the same bounded writer and payload budget.
const _: () = assert!(SYNC_PREFIX.len() == PREFIX.len());
const MAX_ENVELOPE_BYTES: usize = (MAX_CURSOR_BYTES - PREFIX.len()) / 2;
const CURSOR_VERSION: u32 = 1;
const ORDER_VERSION: u32 = 1;
const PROJECTION_SCHEMA_VERSION: u32 = 1;

/// Stable failure categories; adapters emit these as `details.reason`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidCursorReason {
    Malformed,
    Oversized,
    WrongKind,
    WrongStore,
    GenerationMissing,
    WrongGeneration,
    WrongQuery,
    UnsupportedVersion,
    Expired,
    FuturePosition,
}

impl InvalidCursorReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Oversized => "oversized",
            Self::WrongKind => "wrong_kind",
            Self::WrongStore => "wrong_store",
            Self::GenerationMissing => "generation_missing",
            Self::WrongGeneration => "wrong_generation",
            Self::WrongQuery => "wrong_query",
            Self::Expired => "expired",
            Self::FuturePosition => "future_position",
            Self::UnsupportedVersion => "unsupported_version",
        }
    }
}

/// Invalid continuation input always requires restarting without a cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidCursor(pub(crate) InvalidCursorReason);

impl InvalidCursor {
    pub const fn code(self) -> &'static str {
        "invalid_cursor"
    }

    pub const fn reason(self) -> &'static str {
        self.0.as_str()
    }

    pub const fn reason_kind(self) -> InvalidCursorReason {
        self.0
    }

    pub const fn restart_required(self) -> bool {
        true
    }
}

impl fmt::Display for InvalidCursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid cursor ({}); restart pagination without a cursor",
            self.reason()
        )
    }
}

impl Error for InvalidCursor {}

/// Generated continuation failures are not invalid supplied cursors.
#[derive(Debug)]
pub enum CursorEncodeError {
    InvalidContext(InvalidCursor),
    /// Exact complete token size; no oversized token was allocated.
    TooLarge {
        encoded_token_bytes: usize,
    },
    Serialization(serde_json::Error),
}

impl fmt::Display for CursorEncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidContext(error) => error.fmt(formatter),
            Self::TooLarge {
                encoded_token_bytes,
            } => write!(
                formatter,
                "generated cursor requires {encoded_token_bytes} bytes"
            ),
            Self::Serialization(error) => error.fmt(formatter),
        }
    }
}

impl Error for CursorEncodeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidContext(error) => Some(error),
            Self::Serialization(error) => Some(error),
            Self::TooLarge { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CursorKind {
    List,
    Next,
    History,
}

impl<'de> Deserialize<'de> for CursorKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "list" => Ok(Self::List),
            "next" => Ok(Self::Next),
            "history" => Ok(Self::History),
            value => Err(de::Error::unknown_variant(
                value,
                &["list", "next", "history"],
            )),
        }
    }
}

/// Structurally validated continuation data, still unbound and never authority.
///
/// Parse before config/storage access. The private typed boundary is available
/// only after binding against the independently resolved current request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedCursor {
    kind: CursorKind,
    store_id: String,
    generation: String,
    query_fingerprint: String,
    boundary: DecodedBoundary,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum DecodedBoundary {
    Item(ItemReadKey),
    History(HistoryReadKey),
}

impl DecodedCursor {
    /// Validate the bounded wire format and domain keys without expected context.
    pub fn parse(token: &str) -> Result<Self, InvalidCursor> {
        use InvalidCursorReason::*;
        let envelope: Envelope = decode_envelope(token, PREFIX)?;
        if envelope.cursor_version != CURSOR_VERSION
            || envelope.order_version != ORDER_VERSION
            || envelope.projection_schema_version != PROJECTION_SCHEMA_VERSION
        {
            return Err(InvalidCursor(UnsupportedVersion));
        }
        let generation = envelope
            .generation
            .ok_or(InvalidCursor(GenerationMissing))?;
        crate::storage::journal::Generation::parse(&generation)
            .map_err(|_| InvalidCursor(Malformed))?;
        let boundary = match envelope.boundary {
            Boundary::Item(key) => {
                let malformed = || InvalidCursor(Malformed);
                let requester = RequesterId::new(&key.requester).map_err(|_| malformed())?;
                let project = ProjectId::new(&key.project).map_err(|_| malformed())?;
                // Reject rather than silently repair noncanonical identities.
                if requester.as_str() != key.requester || project.as_str() != key.project {
                    return Err(malformed());
                }
                DecodedBoundary::Item(ItemReadKey {
                    id: ItemId::new(requester, project, key.sequence).map_err(|_| malformed())?,
                    captured_at: Timestamp::new(key.captured_at),
                    priority: key.priority.map(Priority::from),
                })
            }
            Boundary::History(key) => DecodedBoundary::History(HistoryReadKey {
                item_revision: Revision::new(key.item_revision)
                    .map_err(|_| InvalidCursor(Malformed))?,
                event_index: key.event_index,
            }),
        };
        if !matches!(
            (&envelope.kind, &boundary),
            (
                CursorKind::List | CursorKind::Next,
                DecodedBoundary::Item(_)
            ) | (CursorKind::History, DecodedBoundary::History(_))
        ) {
            return Err(InvalidCursor(WrongKind));
        }
        Ok(Self {
            kind: envelope.kind,
            store_id: envelope.store_id,
            generation,
            query_fingerprint: envelope.query_fingerprint,
            boundary,
        })
    }

    /// Reject operation swaps before resolving store/query context.
    pub fn require_item_kind(&self, ordering: ItemListOrdering) -> Result<(), InvalidCursor> {
        self.require_kind(match ordering {
            ItemListOrdering::NewestFirst => CursorKind::List,
            ItemListOrdering::Next => CursorKind::Next,
        })
    }

    pub fn require_history_kind(&self) -> Result<(), InvalidCursor> {
        self.require_kind(CursorKind::History)
    }

    fn require_kind(&self, kind: CursorKind) -> Result<(), InvalidCursor> {
        if self.kind == kind {
            Ok(())
        } else {
            Err(InvalidCursor(InvalidCursorReason::WrongKind))
        }
    }
}

/// The expected operation/store/query, reconstructed from each current request.
///
/// Page size and the existing boundary do not affect binding. This object never
/// grants access; callers pass decoded keys through the authorized read use case.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CursorContext {
    kind: CursorKind,
    store_id: String,
    generation: String,
    query_fingerprint: String,
}

impl CursorContext {
    pub fn item_page(
        store_id: impl Into<String>,
        generation: impl Into<String>,
        request: &ItemProjectionPageRequest,
    ) -> Result<Self, InvalidProjectionFilters> {
        let store_id = store_id.into();
        let (kind, operation) = match request.ordering {
            ItemListOrdering::NewestFirst => (CursorKind::List, ItemReadOperation::List),
            ItemListOrdering::Next => (CursorKind::Next, ItemReadOperation::Next),
        };
        let mut bytes = ItemQueryFingerprintInput::new(
            operation,
            &store_id,
            PROJECTION_SCHEMA_VERSION,
            request,
        )?
        .canonical_bytes();
        // Empty normalized predicates intentionally erase irrelevant filters.
        // Resolved mine ownership is nevertheless required cursor scope, even
        // when the intersection cannot match anything. Nonempty predicates
        // already retain ownership, so equivalent explicit filters still match.
        let empty_mine = request.view == NamedView::Mine
            && EffectiveItemFilters::from_request(request)?.is_empty();
        super::append_field(
            &mut bytes,
            empty_mine.then(|| request.configured_requester.as_str()),
        );
        Ok(Self {
            kind,
            store_id,
            generation: generation.into(),
            query_fingerprint: super::sha256(&bytes),
        })
    }

    pub fn history(
        store_id: impl Into<String>,
        generation: impl Into<String>,
        request: &HistoryPageRequest,
    ) -> Self {
        let store_id = store_id.into();
        let mut bytes = b"BIF:history-query:1\0".to_vec();
        super::append_field(&mut bytes, Some(&store_id));
        super::append_field(&mut bytes, Some(request.item_id.requester().as_str()));
        super::append_field(&mut bytes, Some(request.item_id.project().as_str()));
        bytes.extend_from_slice(&request.item_id.sequence().to_be_bytes());
        // History currently has exactly one canonical ordering.
        bytes.extend_from_slice(&ORDER_VERSION.to_be_bytes());
        bytes.extend_from_slice(&PROJECTION_SCHEMA_VERSION.to_be_bytes());
        Self {
            kind: CursorKind::History,
            store_id,
            generation: generation.into(),
            query_fingerprint: super::sha256(&bytes),
        }
    }

    pub fn encode_item_key(&self, key: &ItemReadKey) -> Result<String, CursorEncodeError> {
        self.require_item_kind()
            .map_err(CursorEncodeError::InvalidContext)?;
        self.encode(Boundary::Item(ItemBoundary {
            requester: key.id.requester().as_str(),
            project: key.id.project().as_str(),
            sequence: key.id.sequence(),
            captured_at: key.captured_at.as_str(),
            priority: key.priority.map(WirePriority::from),
        }))
    }

    pub fn decode_item_key(&self, token: &str) -> Result<ItemReadKey, InvalidCursor> {
        self.require_item_kind()?;
        self.bind_item_key(&DecodedCursor::parse(token)?)
    }

    /// Bind already parsed input; callers must still authorize the read use case.
    pub fn bind_item_key(&self, cursor: &DecodedCursor) -> Result<ItemReadKey, InvalidCursor> {
        self.require_item_kind()?;
        let DecodedBoundary::Item(key) = self.bind(cursor)? else {
            return Err(InvalidCursor(InvalidCursorReason::WrongKind));
        };
        Ok(key.clone())
    }

    pub fn encode_history_key(&self, key: &HistoryReadKey) -> Result<String, CursorEncodeError> {
        self.require_history_kind()
            .map_err(CursorEncodeError::InvalidContext)?;
        self.encode(Boundary::History(HistoryBoundary {
            item_revision: key.item_revision.get(),
            event_index: key.event_index,
        }))
    }

    pub fn decode_history_key(&self, token: &str) -> Result<HistoryReadKey, InvalidCursor> {
        self.require_history_kind()?;
        self.bind_history_key(&DecodedCursor::parse(token)?)
    }

    pub fn bind_history_key(
        &self,
        cursor: &DecodedCursor,
    ) -> Result<HistoryReadKey, InvalidCursor> {
        self.require_history_kind()?;
        let DecodedBoundary::History(key) = self.bind(cursor)? else {
            return Err(InvalidCursor(InvalidCursorReason::WrongKind));
        };
        Ok(key.clone())
    }

    fn require_item_kind(&self) -> Result<(), InvalidCursor> {
        if self.kind == CursorKind::History {
            Err(InvalidCursor(InvalidCursorReason::WrongKind))
        } else {
            Ok(())
        }
    }

    fn require_history_kind(&self) -> Result<(), InvalidCursor> {
        if self.kind == CursorKind::History {
            Ok(())
        } else {
            Err(InvalidCursor(InvalidCursorReason::WrongKind))
        }
    }

    fn encode(&self, boundary: Boundary<&str>) -> Result<String, CursorEncodeError> {
        let envelope = Envelope {
            cursor_version: CURSOR_VERSION,
            kind: self.kind,
            store_id: self.store_id.as_str(),
            generation: Some(self.generation.clone()),
            query_fingerprint: self.query_fingerprint.as_str(),
            order_version: ORDER_VERSION,
            projection_schema_version: PROJECTION_SCHEMA_VERSION,
            boundary,
        };
        encode_envelope(PREFIX, &envelope)
    }

    fn bind<'a>(&self, cursor: &'a DecodedCursor) -> Result<&'a DecodedBoundary, InvalidCursor> {
        use InvalidCursorReason::*;
        cursor.require_kind(self.kind)?;
        if cursor.store_id != self.store_id {
            return Err(InvalidCursor(WrongStore));
        }
        if cursor.generation != self.generation {
            return Err(InvalidCursor(WrongGeneration));
        }
        if cursor.query_fingerprint != self.query_fingerprint {
            return Err(InvalidCursor(WrongQuery));
        }
        Ok(&cursor.boundary)
    }
}

/// Constrains the outer JSON value without replacing derived field validation.
struct ObjectOnly<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ObjectOnly<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        object_only(deserializer).map(Self)
    }
}

/// Derived structs also accept positional arrays; cursor objects must be maps.
fn object_only<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct ObjectVisitor<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a cursor object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(ObjectVisitor(PhantomData))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<S = String> {
    cursor_version: u32,
    kind: CursorKind,
    store_id: S,
    // Deserialize legacy absent/null values to a typed generation_missing error.
    generation: Option<String>,
    query_fingerprint: S,
    order_version: u32,
    projection_schema_version: u32,
    boundary: Boundary<S>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(bound(deserialize = "S: Deserialize<'de>"))]
enum Boundary<S = String> {
    Item(#[serde(deserialize_with = "object_only")] ItemBoundary<S>),
    History(#[serde(deserialize_with = "object_only")] HistoryBoundary),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemBoundary<S = String> {
    requester: S,
    project: S,
    sequence: u64,
    captured_at: S,
    #[serde(deserialize_with = "required_nullable")]
    priority: Option<WirePriority>,
}

fn required_nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryBoundary {
    item_revision: u64,
    event_index: u64,
}

#[derive(Serialize)]
enum WirePriority {
    P0,
    P1,
    P2,
    P3,
    P4,
}

impl<'de> Deserialize<'de> for WirePriority {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "P0" => Ok(Self::P0),
            "P1" => Ok(Self::P1),
            "P2" => Ok(Self::P2),
            "P3" => Ok(Self::P3),
            "P4" => Ok(Self::P4),
            value => Err(de::Error::unknown_variant(
                value,
                &["P0", "P1", "P2", "P3", "P4"],
            )),
        }
    }
}

impl From<Priority> for WirePriority {
    fn from(priority: Priority) -> Self {
        match priority {
            Priority::P0 => Self::P0,
            Priority::P1 => Self::P1,
            Priority::P2 => Self::P2,
            Priority::P3 => Self::P3,
            Priority::P4 => Self::P4,
        }
    }
}

impl From<WirePriority> for Priority {
    fn from(priority: WirePriority) -> Self {
        match priority {
            WirePriority::P0 => Self::P0,
            WirePriority::P1 => Self::P1,
            WirePriority::P2 => Self::P2,
            WirePriority::P3 => Self::P3,
            WirePriority::P4 => Self::P4,
        }
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Retain only bounded JSON, but count the complete envelope after overflow.
struct BoundedEnvelope {
    bytes: Vec<u8>,
    total: usize,
}

impl io::Write for BoundedEnvelope {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.total = self
            .total
            .checked_add(bytes.len())
            .filter(|total| *total <= (usize::MAX - PREFIX.len()) / 2)
            .ok_or_else(|| io::Error::other("cursor size overflow"))?;
        if self.total <= MAX_ENVELOPE_BYTES {
            self.bytes.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn decode_envelope<T: de::DeserializeOwned>(token: &str, prefix: &str) -> Result<T, InvalidCursor> {
    use InvalidCursorReason::*;
    if token.len() > MAX_CURSOR_BYTES {
        return Err(InvalidCursor(if prefix == SYNC_PREFIX {
            Malformed
        } else {
            Oversized
        }));
    }
    // Within the size bound, a known prefix selects the family before payload parsing.
    if (prefix == SYNC_PREFIX && token.starts_with(PREFIX))
        || (prefix == PREFIX && token.starts_with(SYNC_PREFIX))
    {
        return Err(InvalidCursor(WrongKind));
    }
    let hex = token.strip_prefix(prefix).ok_or(InvalidCursor(Malformed))?;
    if hex.is_empty() || hex.len() % 2 != 0 {
        return Err(InvalidCursor(Malformed));
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks_exact(2) {
        let high = hex_digit(pair[0]).ok_or(InvalidCursor(Malformed))?;
        let low = hex_digit(pair[1]).ok_or(InvalidCursor(Malformed))?;
        bytes.push(high * 16 + low);
    }
    let ObjectOnly(envelope): ObjectOnly<T> =
        serde_json::from_slice(&bytes).map_err(|_| InvalidCursor(Malformed))?;
    Ok(envelope)
}

fn encode_envelope(prefix: &str, envelope: &impl Serialize) -> Result<String, CursorEncodeError> {
    let mut writer = BoundedEnvelope {
        bytes: Vec::new(),
        total: 0,
    };
    serde_json::to_writer(&mut writer, envelope).map_err(CursorEncodeError::Serialization)?;
    let encoded_token_bytes = prefix.len() + writer.total * 2;
    if encoded_token_bytes > MAX_CURSOR_BYTES {
        return Err(CursorEncodeError::TooLarge {
            encoded_token_bytes,
        });
    }
    let mut token = String::with_capacity(encoded_token_bytes);
    token.push_str(prefix);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in writer.bytes {
        token.push(HEX[(byte >> 4) as usize] as char);
        token.push(HEX[(byte & 15) as usize] as char);
    }
    Ok(token)
}

pub(crate) const SUMMARY_SCHEMA_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScanBoundary<S> {
    requester: S,
    sequence: i64,
}

fn scan_boundary<'de, D: Deserializer<'de>, S: Deserialize<'de>>(
    d: D,
) -> Result<Option<ScanBoundary<S>>, D::Error> {
    object_only(d).map(Some)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncEnvelope<S = String> {
    cursor_version: u32,
    kind: S,
    store_id: S,
    generation: Option<S>,
    project: S,
    summary_schema_version: u32,
    through: i64,
    #[serde(deserialize_with = "required_nullable")]
    high_water: Option<i64>,
    #[serde(
        default,
        deserialize_with = "scan_boundary",
        skip_serializing_if = "Option::is_none"
    )]
    boundary: Option<ScanBoundary<S>>,
}

fn validate_sync_fields(
    store_id: &str,
    through: i64,
    high_water: Option<i64>,
) -> Result<(), InvalidCursor> {
    if store_id.is_empty() || through < 0 || high_water.is_some_and(|h| h <= through) {
        return Err(InvalidCursor(InvalidCursorReason::Malformed));
    }
    Ok(())
}

/// Source and project scope for completed checkpoints and fixed-window continuations.
pub struct SyncCursorContext<'a> {
    store_id: &'a str,
    generation: &'a str,
    project: &'a ProjectId,
}

impl<'a> SyncCursorContext<'a> {
    pub fn new(store_id: &'a str, generation: &'a str, project: &'a ProjectId) -> Self {
        Self {
            store_id,
            generation,
            project,
        }
    }

    pub fn checkpoint(&self, through: i64) -> Result<String, CursorEncodeError> {
        self.encode(through, None, None)
    }

    pub fn continuation(&self, through: i64, high_water: i64) -> Result<String, CursorEncodeError> {
        self.encode(through, Some(high_water), None)
    }

    pub(crate) fn scan(&self, start: i64, after: &ItemId) -> Result<String, CursorEncodeError> {
        self.encode(
            start,
            None,
            Some(ScanBoundary {
                requester: after.requester().as_str(),
                sequence: i64::try_from(after.sequence()).map_err(|_| {
                    CursorEncodeError::InvalidContext(InvalidCursor(InvalidCursorReason::Malformed))
                })?,
            }),
        )
    }

    fn encode(
        &self,
        through: i64,
        high_water: Option<i64>,
        boundary: Option<ScanBoundary<&str>>,
    ) -> Result<String, CursorEncodeError> {
        validate_sync_fields(self.store_id, through, high_water)
            .map_err(CursorEncodeError::InvalidContext)?;
        crate::storage::journal::Generation::parse(self.generation).map_err(|_| {
            CursorEncodeError::InvalidContext(InvalidCursor(InvalidCursorReason::Malformed))
        })?;
        encode_envelope(
            SYNC_PREFIX,
            &SyncEnvelope {
                cursor_version: CURSOR_VERSION,
                kind: if boundary.is_some() { "scan" } else { "sync" },
                boundary,
                store_id: self.store_id,
                generation: Some(self.generation),
                project: self.project.as_str(),
                summary_schema_version: SUMMARY_SCHEMA_VERSION,
                through,
                high_water,
            },
        )
    }
}

/// Structurally valid parameters awaiting source, project and coverage checks.
pub(crate) struct DecodedSyncCursor {
    pub project: ProjectId,
    pub store_id: String,
    pub generation: crate::storage::journal::Generation,
    pub through: i64,
    pub high_water: Option<i64>,
}

impl DecodedSyncCursor {
    pub(super) fn parse(token: &str) -> Result<Self, InvalidCursor> {
        Self::decode(token, "sync").map(|(cursor, _)| cursor)
    }

    pub(super) fn parse_scan(token: &str) -> Result<(Self, ItemId), InvalidCursor> {
        let (cursor, boundary) = Self::decode(token, "scan")?;
        let malformed = InvalidCursor(InvalidCursorReason::Malformed);
        let key = boundary.ok_or(malformed)?;
        let requester = RequesterId::new(&key.requester).map_err(|_| malformed)?;
        if requester.as_str() != key.requester || key.sequence <= 0 || cursor.high_water.is_some() {
            return Err(malformed);
        }
        let id = ItemId::new(requester, cursor.project.clone(), key.sequence as u64)
            .map_err(|_| malformed)?;
        Ok((cursor, id))
    }

    fn decode(
        token: &str,
        kind: &str,
    ) -> Result<(Self, Option<ScanBoundary<String>>), InvalidCursor> {
        use InvalidCursorReason::*;
        let envelope: SyncEnvelope = decode_envelope(token, SYNC_PREFIX)?;
        if envelope.cursor_version != CURSOR_VERSION
            || envelope.summary_schema_version != SUMMARY_SCHEMA_VERSION
        {
            return Err(InvalidCursor(UnsupportedVersion));
        }
        if envelope.kind != kind {
            return Err(InvalidCursor(WrongKind));
        }
        let generation = envelope
            .generation
            .ok_or(InvalidCursor(GenerationMissing))?;
        let generation = crate::storage::journal::Generation::parse(&generation)
            .map_err(|_| InvalidCursor(Malformed))?;
        if kind == "sync" && envelope.boundary.is_some() {
            return Err(InvalidCursor(Malformed));
        }
        let scope = ProjectId::new(&envelope.project).map_err(|_| InvalidCursor(Malformed))?;
        if scope.as_str() != envelope.project {
            return Err(InvalidCursor(Malformed));
        }
        validate_sync_fields(&envelope.store_id, envelope.through, envelope.high_water)?;
        Ok((
            Self {
                project: scope,
                store_id: envelope.store_id,
                generation,
                through: envelope.through,
                high_water: envelope.high_water,
            },
            envelope.boundary,
        ))
    }
}
