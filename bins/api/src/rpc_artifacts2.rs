//! Wave 9 batch 2 — `artifacts.*`, `collections.*` (incl.
//! `collections/records/*`) and sidebar `pins.*` procedures: the
//! Wave-7 gap-table Missing rows for those sections plus their
//! contract siblings (`artifacts.list`, `collections/{list,get,update}`,
//! `pins/{list,reorder}`) so CRUD round-trips close offline.
//! TS sources: `apps/api/src/routes/{content,collections,pins}.ts`,
//! domain logic in `apps/api/src/content/{artifacts,artifact-markup,
//! sidebar-pins}.ts` and `packages/db/src/artifacts/collections.ts`,
//! contracts `packages/contracts/src/artifacts/*.ts`.
//!
//! Store: module-scoped in-memory [`Artifacts2Store`] seeded with the
//! fixture Space (`space_fixture` / `user_fixture`, as in the sibling
//! Wave-9 modules). File bytes stay metadata-only: the decoded size is
//! checked and the canonical base64 is kept in memory for `get`
//! round-trips; no file store is touched (TODO(wave-8+): swap for the
//! Postgres stores + artifact blob store, and resolve the actor via
//! `auth_guard` like `rpc_memory2` instead of the fixture fallback).
//! Markup rendering likewise keeps the original bytes (the marked copy
//! is a standalone sibling row; pixel rendering is an adapter concern).
//!
//! Wire shapes are `rakazo-contracts` structs in the oRPC
//! `{"json": ...}` envelope; errors reuse `rpc::RpcError` typed
//! envelopes. Wiring: [`router`] registers one static
//! `/rpc/<domain>/<procedure>` route per procedure (3-segment paths
//! for `collections/records/*`); static segments shadow the generic
//! `/rpc/{domain}/{procedure}` route in rpc.rs.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_contracts::{
    artifacts::{
        ArchiveCollectionRecordInput, Artifact, ArtifactIdInput, ArtifactVersion,
        ArtifactWithContent, ArtifactWithVersionCount, CALENDAR_COLLECTION_KIND,
        COLLECTION_NAME_MAX_LENGTH, Collection, CollectionArchiveInput, CollectionField,
        CollectionFieldType, CollectionIdInput, CollectionRecord, CollectionRecordActivity,
        CollectionRecordKeyInput, CollectionRecordKeyKind, CollectionRecordRefInput,
        CollectionRecordRelationLink, CollectionRelationDirection, CollectionView,
        CollectionViewType, CollectionsListInput, CreateArtifactInput, CreateCollectionInput,
        GetArtifactInput, ImageMark, ListCollectionRecordsInput, ListSpaceArtifactsInput,
        ListSpaceArtifactsOutput, ListVersionsInput, MarkUpArtifactInput, OkOutput, PageIconColor,
        PinsListInput, PinsReorderInput, SaveCollectionRecordInput, SidebarPin,
        SidebarPinCollection, SidebarPinPage, SidebarPinTargetInput, UpdateCollectionInput,
    },
    ids::{Id, IsoDate},
    threads_attachments::is_attachment_image_mime_type,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::rpc::{ClientErrorKind, RpcError, client_error_status};

const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
const FIXTURE_USER: &str = "user_fixture";
const FIXTURE_SPACE: &str = "space_fixture";
pub(crate) const ARTIFACT_NAME_MAX_LENGTH: usize = 255;
pub(crate) const ARTIFACT_DESCRIPTION_MAX_LENGTH: usize = 280;
pub(crate) const ATTACHMENT_MAX_BYTES: usize = 10 * 1024 * 1024;
const MCP_APP_MIME_TYPE: &str = "text/html;profile=mcp-app";
const STEP_SCREENSHOT_PROFILE: &str = ";profile=step-screenshot";
const POSITION_STEP: f64 = 1024.0;
const MAX_SIDEBAR_PINS: usize = 200;

pub(crate) fn sid(value: &str) -> Id {
    Id::new(value.to_owned()).expect("seed id is non-empty without NUL")
}

fn iso(value: &str) -> IsoDate {
    IsoDate::new(value.to_owned()).expect("seed timestamp is RFC3339")
}

fn now_iso() -> IsoDate {
    iso(&chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string())
}

pub(crate) fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

pub(crate) fn to_value<T: serde::Serialize>(value: T) -> Value {
    serde_json::to_value(value).expect("contracts value serializes")
}

pub(crate) fn bad_request(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "BAD_REQUEST",
        message: message.into(),
        status: client_error_status(ClientErrorKind::BadRequest),
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: client_error_status(ClientErrorKind::Conflict),
    }
}

pub(crate) fn not_found(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.into(),
        status: client_error_status(ClientErrorKind::NotFound),
    }
}

/// TS `IsolationError`: another Space's (or member's) row reads as missing.
pub(crate) fn isolation_not_found() -> RpcError {
    not_found("Resource not found")
}

/// TS `ChatMovedError` (CONFLICT, "This chat changed. Open it again to send.").
pub(crate) fn chat_moved() -> RpcError {
    conflict("This chat changed. Open it again to send.")
}

pub(crate) fn is_step_screenshot(mime_type: &str) -> bool {
    mime_type.ends_with(STEP_SCREENSHOT_PROFILE)
}

pub(crate) fn is_hidden_mime(mime_type: &str) -> bool {
    mime_type == MCP_APP_MIME_TYPE || is_step_screenshot(mime_type)
}

/// Strict base64 decode (TS `decodeAttachmentBase64` accepts canonical
/// padded base64 only). Returns None on any malformed input.
pub(crate) fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let chunks = bytes.len() / 4;
    for (i, chunk) in bytes.chunks(4).enumerate() {
        let last = i + 1 == chunks;
        let pad = chunk.iter().filter(|&&b| b == b'=').count();
        if pad > 0 && !last {
            return None;
        }
        if pad > 2
            || (pad == 1 && chunk[3] != b'=')
            || (pad == 2 && (chunk[2] != b'=' || chunk[3] != b'='))
        {
            return None;
        }
        let mut acc: u32 = 0;
        for (j, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                if j < 2 {
                    return None;
                }
                acc <<= 6;
            } else {
                acc = (acc << 6) | val(b)?;
            }
        }
        out.push((acc >> 16) as u8);
        if pad < 2 {
            out.push((acc >> 8) as u8);
        }
        if pad < 1 {
            out.push(acc as u8);
        }
    }
    // Reject non-canonical trailing bits (Buffer.from round-trips them away).
    if encode_base64(&out) != input {
        return None;
    }
    Some(out)
}

pub(crate) fn encode_base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let acc = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(acc >> 18) as usize & 63] as char);
        out.push(ALPHABET[(acc >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(acc >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[acc as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn encode_base64url(data: &[u8]) -> String {
    encode_base64(data)
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_owned()
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let mut standard: String = input
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    while !standard.len().is_multiple_of(4) {
        standard.push('=');
    }
    decode_base64(&standard)
}

/// TS artifact list cursor (`v1.` + base64url JSON); same field checks.
#[derive(serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ArtifactListCursor {
    pub(crate) created_at: String,
    pub(crate) id: String,
    pub(crate) bot_id: Option<String>,
    pub(crate) made_by_bots: bool,
    pub(crate) as_of: String,
}

pub(crate) fn encode_artifact_cursor(cursor: &ArtifactListCursor) -> String {
    let json = serde_json::to_string(cursor).expect("cursor serializes");
    format!("v1.{}", encode_base64url(json.as_bytes()))
}

pub(crate) fn decode_artifact_cursor(value: &str) -> Result<ArtifactListCursor, RpcError> {
    let invalid = || bad_request("Invalid artifact cursor");
    let payload = value.strip_prefix("v1.").ok_or_else(invalid)?;
    let bytes = decode_base64url(payload).ok_or_else(invalid)?;
    let text = String::from_utf8(bytes).map_err(|_| invalid())?;
    let parsed: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    let created_at = parsed
        .get("createdAt")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let id = parsed
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if id.is_empty() || id.contains('\0') {
        return Err(invalid());
    }
    let as_of = parsed
        .get("asOf")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if chrono::DateTime::parse_from_rfc3339(created_at).is_err()
        || chrono::DateTime::parse_from_rfc3339(as_of).is_err()
    {
        return Err(invalid());
    }
    let bot_id = match parsed.get("botId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if !text.contains('\0') => Some(text.clone()),
        _ => return Err(invalid()),
    };
    let made_by_bots = match parsed.get("madeByBots") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        _ => return Err(invalid()),
    };
    Ok(ArtifactListCursor {
        created_at: created_at.to_owned(),
        id: id.to_owned(),
        bot_id,
        made_by_bots,
        as_of: as_of.to_owned(),
    })
}

#[derive(Clone)]
struct ArtifactRow {
    id: Id,
    space_id: Id,
    user_id: Id,
    bot_id: Option<Id>,
    group_id: Option<Id>,
    run_id: Option<Id>,
    member_user_id: Option<Id>,
    root_id: Option<Id>,
    name: String,
    description: Option<String>,
    mime_type: String,
    size: i64,
    version: i64,
    standalone: bool,
    client_nonce: Option<String>,
    content_base64: String,
    created_at: IsoDate,
}

impl ArtifactRow {
    fn family_id(&self) -> Id {
        self.root_id.clone().unwrap_or_else(|| self.id.clone())
    }

    fn visible_to_fixture(&self) -> bool {
        self.space_id.as_str() == FIXTURE_SPACE
            && self
                .member_user_id
                .as_ref()
                .is_none_or(|member| member.as_str() == FIXTURE_USER)
    }

    fn to_artifact(&self) -> Artifact {
        Artifact {
            id: self.id.clone(),
            bot_id: self.bot_id.clone(),
            group_id: self.group_id.clone(),
            run_id: self.run_id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            mime_type: self.mime_type.clone(),
            size: self.size,
            version: self.version,
            created_at: self.created_at.as_str().to_owned(),
        }
    }

    fn to_with_content(&self) -> ArtifactWithContent {
        ArtifactWithContent {
            artifact: self.to_artifact(),
            content_base64: self.content_base64.clone(),
        }
    }
}

#[derive(Clone)]
struct RecordRow {
    id: Id,
    collection_id: Id,
    space_id: Id,
    values: BTreeMap<String, Value>,
    starts_at: Option<IsoDate>,
    ends_at: Option<IsoDate>,
    all_day: bool,
    keys: Vec<CollectionRecordKeyInput>,
    created_by_bot_id: Option<Id>,
    created_by_user_id: Option<Id>,
    archived_at: Option<IsoDate>,
    created_at: IsoDate,
    updated_at: IsoDate,
}

impl RecordRow {
    fn to_dto(&self) -> CollectionRecord {
        CollectionRecord {
            id: self.id.clone(),
            collection_id: self.collection_id.clone(),
            space_id: self.space_id.clone(),
            values: self.values.clone(),
            starts_at: self.starts_at.clone(),
            ends_at: self.ends_at.clone(),
            all_day: self.all_day,
            keys: self.keys.clone(),
            relations: None,
            created_by_bot_id: self.created_by_bot_id.clone(),
            created_by_user_id: self.created_by_user_id.clone(),
            archived_at: self.archived_at.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

#[derive(Clone)]
struct RelationRow {
    from_record_id: Id,
    field_id: String,
    to_record_id: Id,
}

#[derive(Clone)]
struct PageRow {
    id: Id,
    title: String,
    icon: Option<String>,
    icon_color: Option<PageIconColor>,
    bot_id: Option<Id>,
    group_id: Option<Id>,
    pinned: bool,
}

#[derive(Clone)]
struct PinRow {
    id: Id,
    page_id: Option<Id>,
    collection_id: Option<Id>,
    position: f64,
    created_at: IsoDate,
}

#[derive(Default)]
struct Inner {
    artifacts: Vec<ArtifactRow>,
    collections: Vec<Collection>,
    records: Vec<RecordRow>,
    relations: Vec<RelationRow>,
    activities: Vec<CollectionRecordActivity>,
    pages: HashMap<String, PageRow>,
    pins: Vec<PinRow>,
    next_artifact: u64,
    next_collection: u64,
    next_record: u64,
    next_pin: u64,
}

/// In-memory artifacts/collections/pins store. TODO(wave-8+): swap the
/// vectors for the Postgres tables behind the same seams.
pub struct Artifacts2Store {
    inner: Mutex<Inner>,
}

impl Default for Artifacts2Store {
    fn default() -> Self {
        Self::new_seeded()
    }
}

fn seed_field(id: &str, name: &str, field_type: CollectionFieldType) -> CollectionField {
    CollectionField {
        id: id.to_owned(),
        name: name.to_owned(),
        field_type,
        required: None,
        primary: None,
        options: None,
        target_collection_id: None,
    }
}

impl Artifacts2Store {
    pub fn new_seeded() -> Self {
        let mut inner = Inner::default();
        let space = sid(FIXTURE_SPACE);
        let user = sid(FIXTURE_USER);
        let seed_artifact = |inner: &mut Inner,
                             id: &str,
                             root: Option<&str>,
                             version: i64,
                             bot: Option<&str>,
                             run: Option<&str>,
                             name: &str,
                             mime: &str,
                             content: &str,
                             created: &str| {
            let bytes = decode_base64(content).expect("seed content is canonical base64");
            inner.artifacts.push(ArtifactRow {
                id: sid(id),
                space_id: space.clone(),
                user_id: user.clone(),
                bot_id: bot.map(sid),
                group_id: None,
                run_id: run.map(sid),
                member_user_id: None,
                root_id: root.map(sid),
                name: name.to_owned(),
                description: None,
                mime_type: mime.to_owned(),
                size: bytes.len() as i64,
                version,
                standalone: false,
                client_nonce: None,
                content_base64: content.to_owned(),
                created_at: iso(created),
            });
        };
        seed_artifact(
            &mut inner,
            "artifact_fixture_report",
            None,
            1,
            Some("bot_fixture_chief"),
            None,
            "report.txt",
            "text/plain",
            "aGVsbG8=",
            "2026-12-11T00:00:00.000Z",
        );
        seed_artifact(
            &mut inner,
            "artifact_fixture_report_v2",
            Some("artifact_fixture_report"),
            2,
            Some("bot_fixture_chief"),
            None,
            "report.txt",
            "text/plain",
            "d29ybGQh",
            "2026-12-11T00:01:00.000Z",
        );
        seed_artifact(
            &mut inner,
            "artifact_fixture_photo",
            None,
            1,
            Some("bot_fixture_chief"),
            None,
            "photo.png",
            "image/png",
            "iVBORw0KGgo=",
            "2026-12-11T00:02:00.000Z",
        );
        seed_artifact(
            &mut inner,
            "artifact_fixture_run_output",
            None,
            1,
            Some("bot_fixture_chief"),
            Some("run_fixture_1"),
            "output.log",
            "text/plain",
            "bG9nLWxpbmU=",
            "2026-12-11T00:03:00.000Z",
        );

        let mut title = seed_field("title", "Title", CollectionFieldType::Text);
        title.primary = Some(true);
        title.required = Some(true);
        let mut status = seed_field("status", "Status", CollectionFieldType::Select);
        status.options = Some(vec![
            rakazo_contracts::artifacts::CollectionFieldOption {
                id: "open".into(),
                label: "Open".into(),
                color: None,
            },
            rakazo_contracts::artifacts::CollectionFieldOption {
                id: "done".into(),
                label: "Done".into(),
                color: None,
            },
        ]);
        let mut related = seed_field("related", "Related", CollectionFieldType::Relation);
        related.target_collection_id = Some(sid("collection_fixture_contacts"));
        inner.collections.push(Collection {
            id: sid("collection_fixture_contacts"),
            space_id: space.clone(),
            name: "Contacts".into(),
            icon: None,
            icon_color: None,
            created_by_bot_id: None,
            created_by_user_id: Some(user.clone()),
            member_user_id: None,
            kind: None,
            fields: vec![
                title.clone(),
                status.clone(),
                seed_field("notes", "Notes", CollectionFieldType::Text),
                related,
            ],
            views: vec![CollectionView {
                id: "table".into(),
                name: "Table".into(),
                view_type: CollectionViewType::Table,
                group_by_field_id: None,
                sort_by_field_id: None,
                sort_direction: None,
                visible_field_ids: None,
            }],
            archived_at: None,
            created_at: iso(SEED_TIME),
            updated_at: iso(SEED_TIME),
            record_count: None,
            pinned: None,
        });
        inner.collections.push(Collection {
            id: sid("collection_fixture_calendar"),
            space_id: space.clone(),
            name: "Calendar".into(),
            icon: None,
            icon_color: None,
            created_by_bot_id: None,
            created_by_user_id: Some(user.clone()),
            member_user_id: None,
            kind: Some(CALENDAR_COLLECTION_KIND.to_owned()),
            fields: vec![
                title,
                status,
                seed_field("notes", "Notes", CollectionFieldType::Text),
            ],
            views: vec![],
            archived_at: None,
            created_at: iso(SEED_TIME),
            updated_at: iso(SEED_TIME),
            record_count: None,
            pinned: None,
        });
        let record_values = |pairs: &[(&str, &str)]| -> BTreeMap<String, Value> {
            pairs
                .iter()
                .map(|&(k, v)| (k.to_string(), Value::String(v.to_string())))
                .collect()
        };
        inner.records.push(RecordRow {
            id: sid("record_fixture_1"),
            collection_id: sid("collection_fixture_contacts"),
            space_id: space.clone(),
            values: record_values(&[
                ("title", "Ada Lovelace"),
                ("status", "open"),
                ("notes", "VIP"),
            ]),
            starts_at: None,
            ends_at: None,
            all_day: false,
            keys: vec![CollectionRecordKeyInput {
                kind: CollectionRecordKeyKind::Email,
                value: "ada@example.com".into(),
            }],
            created_by_bot_id: None,
            created_by_user_id: Some(user.clone()),
            archived_at: None,
            created_at: iso(SEED_TIME),
            updated_at: iso(SEED_TIME),
        });
        inner.records.push(RecordRow {
            id: sid("record_fixture_2"),
            collection_id: sid("collection_fixture_contacts"),
            space_id: space.clone(),
            values: record_values(&[("title", "Grace Hopper"), ("status", "done")]),
            starts_at: None,
            ends_at: None,
            all_day: false,
            keys: vec![],
            created_by_bot_id: None,
            created_by_user_id: Some(user.clone()),
            archived_at: None,
            created_at: iso(SEED_TIME),
            updated_at: iso(SEED_TIME),
        });
        inner.relations.push(RelationRow {
            from_record_id: sid("record_fixture_1"),
            field_id: "related".into(),
            to_record_id: sid("record_fixture_2"),
        });
        inner.activities.push(CollectionRecordActivity {
            id: sid("activity_fixture_1"),
            record_id: sid("record_fixture_1"),
            kind: "source_seen".into(),
            source_id: "fixture".into(),
            occurred_at: iso(SEED_TIME),
            created_at: iso(SEED_TIME),
        });
        inner.pages.insert(
            "page_fixture_1".into(),
            PageRow {
                id: sid("page_fixture_1"),
                title: "Roadmap".into(),
                icon: None,
                icon_color: None,
                bot_id: Some(sid("bot_fixture_chief")),
                group_id: None,
                pinned: true,
            },
        );
        inner.pages.insert(
            "page_fixture_2".into(),
            PageRow {
                id: sid("page_fixture_2"),
                title: "Notes".into(),
                icon: None,
                icon_color: None,
                bot_id: Some(sid("bot_fixture_helper")),
                group_id: None,
                pinned: false,
            },
        );
        inner.pins.push(PinRow {
            id: sid("pin_fixture_1"),
            page_id: Some(sid("page_fixture_1")),
            collection_id: None,
            position: POSITION_STEP,
            created_at: iso(SEED_TIME),
        });
        inner.pins.push(PinRow {
            id: sid("pin_fixture_2"),
            page_id: None,
            collection_id: Some(sid("collection_fixture_contacts")),
            position: POSITION_STEP * 2.0,
            created_at: iso(SEED_TIME),
        });
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Dispatch one procedure (`procedure` may carry a slash for
    /// `collections/records/<name>`).
    pub fn dispatch(
        &self,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let mut inner = self.lock();
        match (domain, procedure) {
            ("artifacts", "list") => artifacts_list(&inner, input),
            ("artifacts", "listSpace") => artifacts_list_space(&inner, input),
            ("artifacts", "listVersions") => artifacts_list_versions(&inner, input),
            ("artifacts", "create") => artifacts_create(&mut inner, input),
            ("artifacts", "get") => artifacts_get(&inner, input),
            ("artifacts", "getById") => artifacts_get_by_id(&inner, input),
            ("artifacts", "markUp") => artifacts_mark_up(&mut inner, input),
            ("artifacts", "remove") => artifacts_remove(&mut inner, input),
            ("collections", "list") => collections_list(&inner, input),
            ("collections", "get") => collections_get(&inner, input),
            ("collections", "create") => collections_create(&mut inner, input),
            ("collections", "update") => collections_update(&mut inner, input),
            ("collections", "archive") => collections_archive(&mut inner, input),
            ("collections", "records/list") => records_list(&inner, input),
            ("collections", "records/save") => records_save(&mut inner, input),
            ("collections", "records/archive") => records_archive(&mut inner, input),
            ("collections", "records/relations") => records_relations(&inner, input),
            ("collections", "records/activities") => records_activities(&inner, input),
            ("pins", "list") => pins_list(&inner, input),
            ("pins", "pin") => pins_pin(&mut inner, input),
            ("pins", "unpin") => pins_unpin(&mut inner, input),
            ("pins", "reorder") => pins_reorder(&mut inner, input),
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }
}

/// TS `threadTarget` superRefine over the flattened target map:
/// exactly one of `botId` / `groupId`.
pub(crate) fn target_of(
    target: &serde_json::Map<String, Value>,
) -> Result<(Option<Id>, Option<Id>), RpcError> {
    let bot = target
        .get("botId")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty());
    let group = target
        .get("groupId")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty());
    match (bot, group) {
        (Some(bot), None) => Ok((Some(sid(bot)), None)),
        (None, Some(group)) => Ok((None, Some(sid(group)))),
        _ => Err(bad_request("Provide exactly one of botId or groupId")),
    }
}

pub(crate) fn validate_nonce(nonce: &str) -> Result<(), RpcError> {
    if nonce.is_empty() || nonce.chars().count() > 200 || nonce.contains('\0') {
        return Err(bad_request("Invalid clientNonce"));
    }
    Ok(())
}

/// TS `findReplayedArtifact`: same Space+user+nonce returns the earlier
/// row; a nonce reused for another chat is an isolation error.
fn find_replayed(
    inner: &Inner,
    bot_id: Option<&Id>,
    group_id: Option<&Id>,
    nonce: &str,
) -> Result<Option<usize>, RpcError> {
    let Some(idx) = inner.artifacts.iter().position(|row| {
        row.space_id.as_str() == FIXTURE_SPACE
            && row.user_id.as_str() == FIXTURE_USER
            && row.client_nonce.as_deref() == Some(nonce)
    }) else {
        return Ok(None);
    };
    let row = &inner.artifacts[idx];
    let same_target = match group_id {
        Some(group) => row.group_id.as_ref() == Some(group),
        None => row.bot_id.as_ref() == bot_id && row.group_id.is_none(),
    };
    if !same_target {
        return Err(isolation_not_found());
    }
    Ok(Some(idx))
}

/// TS `findClientArtifact`: visible, not a step screenshot, scope-matched.
fn find_client_artifact(
    inner: &Inner,
    artifact_id: &Id,
    bot_id: Option<&Id>,
    group_id: Option<&Id>,
) -> Result<usize, RpcError> {
    let idx = inner
        .artifacts
        .iter()
        .position(|row| row.id == *artifact_id && row.visible_to_fixture())
        .filter(|&idx| {
            let row = &inner.artifacts[idx];
            !is_step_screenshot(&row.mime_type)
                && match group_id {
                    Some(group) => row.group_id.as_ref() == Some(group),
                    None => match bot_id {
                        Some(bot) => row.bot_id.as_ref() == Some(bot) && row.group_id.is_none(),
                        None => true,
                    },
                }
        })
        .ok_or_else(isolation_not_found)?;
    Ok(idx)
}

#[derive(Deserialize)]
pub(crate) struct ArtifactBotListInput {
    #[serde(rename = "botId")]
    pub(crate) bot_id: Id,
}

/// `artifacts.list` (TS content.ts): the bot's own listed files.
fn artifacts_list(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: ArtifactBotListInput = parse(input, "artifacts.list")?;
    let rows: Vec<Artifact> = inner
        .artifacts
        .iter()
        .filter(|row| {
            row.visible_to_fixture()
                && row.bot_id.as_ref() == Some(&parsed.bot_id)
                && row.group_id.is_none()
                && !is_hidden_mime(&row.mime_type)
        })
        .map(ArtifactRow::to_artifact)
        .collect();
    Ok(to_value(rows))
}

/// `artifacts.listSpace`: latest version per family, newest first,
/// with the TS `v1.` cursor freezing the version set (`asOf`).
fn artifacts_list_space(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: ListSpaceArtifactsInput = parse(input, "artifacts.listSpace")?;
    if parsed.limit.is_some_and(|limit| !(1..=60).contains(&limit)) {
        return Err(bad_request(
            "artifacts.listSpace input is invalid: limit out of range",
        ));
    }
    let take = parsed.limit.unwrap_or(30).clamp(1, 60) as usize;
    let made_by_bots = parsed.made_by_bots.unwrap_or(false);
    let scope_bot = parsed.bot_id.clone();
    let mut as_of = now_iso().as_str().to_owned();
    let mut cursor_pos: Option<(String, String)> = None;
    if let Some(cursor) = &parsed.cursor {
        let decoded = decode_artifact_cursor(cursor)?;
        let cursor_bot = decoded.bot_id.as_deref().map(sid);
        if cursor_bot != scope_bot || decoded.made_by_bots != made_by_bots {
            return Err(bad_request("Invalid artifact cursor"));
        }
        as_of = decoded.as_of;
        cursor_pos = Some((decoded.created_at, decoded.id));
    }
    // Scoped rows: fixture Space, member-visible, not hidden, created by asOf.
    let scoped: Vec<&ArtifactRow> = inner
        .artifacts
        .iter()
        .filter(|row| {
            row.visible_to_fixture()
                && !is_hidden_mime(&row.mime_type)
                && row.created_at.as_str() <= as_of.as_str()
                && scope_bot
                    .as_ref()
                    .is_none_or(|bot| row.bot_id.as_ref() == Some(bot))
        })
        .collect();
    // Latest version per family + family counts.
    let mut families: BTreeMap<String, (usize, i64)> = BTreeMap::new();
    for (idx, row) in scoped.iter().enumerate() {
        let entry = families
            .entry(row.family_id().as_str().to_owned())
            .or_insert((idx, 0));
        entry.1 += 1;
        if row.version > scoped[entry.0].version {
            entry.0 = idx;
        }
    }
    let mut latest: Vec<(&ArtifactRow, i64)> = families
        .into_values()
        .map(|(idx, count)| (scoped[idx], count))
        .collect();
    if made_by_bots {
        latest.retain(|(row, _)| row.run_id.is_some());
    }
    if let Some((created_at, id)) = &cursor_pos {
        latest.retain(|(row, _)| {
            (row.created_at.as_str(), row.id.as_str()) < (created_at.as_str(), id.as_str())
        });
    }
    latest.sort_by(|a, b| {
        b.0.created_at
            .as_str()
            .cmp(a.0.created_at.as_str())
            .then_with(|| b.0.id.as_str().cmp(a.0.id.as_str()))
    });
    let has_more = latest.len() > take;
    let page: Vec<(&ArtifactRow, i64)> = latest.into_iter().take(take).collect();
    let next_cursor = if has_more {
        page.last().map(|(row, _)| {
            encode_artifact_cursor(&ArtifactListCursor {
                created_at: row.created_at.as_str().to_owned(),
                id: row.id.as_str().to_owned(),
                bot_id: scope_bot.as_ref().map(|bot| bot.as_str().to_owned()),
                made_by_bots,
                as_of: as_of.clone(),
            })
        })
    } else {
        None
    };
    let items: Vec<ArtifactWithVersionCount> = page
        .into_iter()
        .map(|(row, version_count)| ArtifactWithVersionCount {
            artifact: Artifact {
                id: row.family_id(),
                ..row.to_artifact()
            },
            version_count,
        })
        .collect();
    Ok(to_value(ListSpaceArtifactsOutput { items, next_cursor }))
}

/// `artifacts.listVersions`: every version of a family, newest first.
fn artifacts_list_versions(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: ListVersionsInput = parse(input, "artifacts.listVersions")?;
    let anchor = find_client_artifact(inner, &parsed.family_id, None, None)?;
    let root = inner.artifacts[anchor].family_id();
    let mut rows: Vec<&ArtifactRow> = inner
        .artifacts
        .iter()
        .filter(|row| row.visible_to_fixture() && row.family_id() == root)
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.version));
    let out: Vec<ArtifactVersion> = rows
        .into_iter()
        .map(|row| ArtifactVersion {
            id: row.id.clone(),
            version: row.version,
            name: row.name.clone(),
            created_at: row.created_at.as_str().to_owned(),
        })
        .collect();
    Ok(to_value(out))
}

/// Shared insert for `create` / `markUp` (TS `storeOwnedArtifact`):
/// a same-name, same-target upload becomes the next family version
/// unless standalone. The fixture bots are shared chats, so the
/// member audience is null (TS `privateMemberFor`).
#[allow(clippy::too_many_arguments)]
fn insert_artifact(
    inner: &mut Inner,
    bot_id: Option<Id>,
    group_id: Option<Id>,
    name: String,
    description: Option<String>,
    mime_type: String,
    content_base64: String,
    size: i64,
    client_nonce: Option<String>,
    standalone: bool,
) -> Artifact {
    let (root_id, version) = if standalone {
        (None, 1)
    } else {
        let family: Vec<&ArtifactRow> = inner
            .artifacts
            .iter()
            .filter(|row| {
                !row.standalone
                    && row.space_id.as_str() == FIXTURE_SPACE
                    && row.bot_id == bot_id
                    && row.group_id == group_id
                    && row.member_user_id.is_none()
                    && row.name == name
            })
            .collect();
        match family.iter().max_by_key(|row| row.version) {
            Some(latest) => (Some(latest.family_id()), latest.version + 1),
            None => (None, 1),
        }
    };
    inner.next_artifact += 1;
    let row = ArtifactRow {
        id: sid(&format!("artifact_new_{}", inner.next_artifact)),
        space_id: sid(FIXTURE_SPACE),
        user_id: sid(FIXTURE_USER),
        bot_id,
        group_id,
        run_id: None,
        member_user_id: None,
        root_id,
        name,
        description,
        mime_type,
        size,
        version,
        standalone,
        client_nonce,
        content_base64,
        created_at: now_iso(),
    };
    let artifact = row.to_artifact();
    inner.artifacts.push(row);
    artifact
}

/// `artifacts.create`: nonce replay first (TS `createOwnedArtifact`),
/// then base64/size validation, then the versioned insert.
fn artifacts_create(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: CreateArtifactInput = parse(input, "artifacts.create")?;
    let (bot_id, group_id) = target_of(&parsed.target)?;
    if parsed.name.is_empty()
        || parsed.name.chars().count() > ARTIFACT_NAME_MAX_LENGTH
        || parsed.name.trim().is_empty()
    {
        return Err(bad_request("artifacts.create input is invalid: name"));
    }
    if parsed
        .description
        .as_deref()
        .is_some_and(|description| description.chars().count() > ARTIFACT_DESCRIPTION_MAX_LENGTH)
    {
        return Err(bad_request(
            "artifacts.create input is invalid: description",
        ));
    }
    if parsed.mime_type.is_empty() || parsed.mime_type.contains('\0') {
        return Err(bad_request("artifacts.create input is invalid: mimeType"));
    }
    if parsed.content_base64.is_empty() {
        return Err(bad_request(
            "artifacts.create input is invalid: contentBase64",
        ));
    }
    if let Some(nonce) = &parsed.client_nonce {
        validate_nonce(nonce)?;
        if let Some(idx) = find_replayed(inner, bot_id.as_ref(), group_id.as_ref(), nonce)? {
            return Ok(to_value(inner.artifacts[idx].to_artifact()));
        }
    }
    let bytes = decode_base64(&parsed.content_base64)
        .ok_or_else(|| bad_request("Attachment content is not valid base64"))?;
    if bytes.is_empty() {
        return Err(bad_request("Attachment content is empty"));
    }
    if bytes.len() > ATTACHMENT_MAX_BYTES {
        return Err(bad_request("Attachment exceeds the size limit"));
    }
    let description = parsed
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let artifact = insert_artifact(
        inner,
        bot_id,
        group_id,
        parsed.name,
        description,
        parsed.mime_type,
        encode_base64(&bytes),
        bytes.len() as i64,
        parsed.client_nonce,
        false,
    );
    Ok(to_value(artifact))
}

/// `artifacts.get`: scope-checked read with content.
fn artifacts_get(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: GetArtifactInput = parse(input, "artifacts.get")?;
    let (bot_id, group_id) = target_of(&parsed.target)?;
    let idx = find_client_artifact(
        inner,
        &parsed.artifact_id,
        bot_id.as_ref(),
        group_id.as_ref(),
    )?;
    Ok(to_value(inner.artifacts[idx].to_with_content()))
}

/// `artifacts.getById`: space-scoped read with content, no bot/group scope.
fn artifacts_get_by_id(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: ArtifactIdInput = parse(input, "artifacts.getById")?;
    let idx = find_client_artifact(inner, &parsed.artifact_id, None, None)?;
    Ok(to_value(inner.artifacts[idx].to_with_content()))
}

fn validate_point(point: &(f64, f64)) -> Result<(), RpcError> {
    if !(0.0..=1.0).contains(&point.0) || !(0.0..=1.0).contains(&point.1) {
        return Err(bad_request(
            "artifacts.markUp input is invalid: mark point out of range",
        ));
    }
    Ok(())
}

/// TS `ImageMarksSchema` bounds beyond serde's discriminated union.
pub(crate) fn validate_marks(marks: &[ImageMark]) -> Result<(), RpcError> {
    if marks.is_empty() || marks.len() > 20 {
        return Err(bad_request("artifacts.markUp input is invalid: marks"));
    }
    for mark in marks {
        match mark {
            ImageMark::Stroke { points } => {
                if points.len() < 2 || points.len() > 500 {
                    return Err(bad_request(
                        "artifacts.markUp input is invalid: stroke points",
                    ));
                }
                for point in points {
                    validate_point(point)?;
                }
            }
            ImageMark::Box { from, to_ } => {
                validate_point(from)?;
                validate_point(to_)?;
            }
            ImageMark::Pin { at } => validate_point(at)?,
        }
    }
    Ok(())
}

pub(crate) fn image_extension_for_mime(mime_type: &str) -> &'static str {
    match mime_type {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        _ => "",
    }
}

/// `artifacts.markUp`: a standalone marked copy beside the original
/// (TS `markUpArtifact`); bytes stay metadata-only offline, so the
/// copy carries the original content until the render adapter lands.
fn artifacts_mark_up(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: MarkUpArtifactInput = parse(input, "artifacts.markUp")?;
    let (bot_id, group_id) = target_of(&parsed.target)?;
    validate_nonce(&parsed.client_nonce)?;
    validate_marks(&parsed.marks)?;
    if let Some(idx) = find_replayed(
        inner,
        bot_id.as_ref(),
        group_id.as_ref(),
        &parsed.client_nonce,
    )? {
        return Ok(to_value(inner.artifacts[idx].to_artifact()));
    }
    let idx = find_client_artifact(
        inner,
        &parsed.artifact_id,
        bot_id.as_ref(),
        group_id.as_ref(),
    )?;
    let original = inner.artifacts[idx].clone();
    if original.member_user_id.is_some() {
        return Err(chat_moved());
    }
    if !is_attachment_image_mime_type(&original.mime_type) {
        return Err(bad_request("Only a picture can be marked up."));
    }
    if original.mime_type == "image/gif" {
        return Err(bad_request("Only a picture can be marked up."));
    }
    let stem = original
        .name
        .rsplit_once('.')
        .map_or(original.name.as_str(), |(stem, _)| stem);
    let stem = if stem.is_empty() { "picture" } else { stem };
    let suffix = format!("-marked{}", image_extension_for_mime(&original.mime_type));
    let keep = ARTIFACT_NAME_MAX_LENGTH.saturating_sub(suffix.chars().count());
    let name: String = stem.chars().take(keep).collect::<String>() + &suffix;
    let artifact = insert_artifact(
        inner,
        bot_id,
        group_id,
        name,
        None,
        original.mime_type.clone(),
        original.content_base64.clone(),
        original.size,
        Some(parsed.client_nonce),
        true,
    );
    Ok(to_value(artifact))
}

/// `artifacts.remove`: delete the whole version family (TS
/// `deleteArtifactFamily`); a missing family is an isolation error.
fn artifacts_remove(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: ArtifactIdInput = parse(input, "artifacts.remove")?;
    let anchor = find_client_artifact(inner, &parsed.artifact_id, None, None)?;
    let root = inner.artifacts[anchor].family_id();
    inner
        .artifacts
        .retain(|row| !row.visible_to_fixture() || row.family_id() != root);
    Ok(to_value(OkOutput { ok: true }))
}

fn collection_visible(inner: &Inner, collection_id: &Id) -> Option<usize> {
    inner.collections.iter().position(|collection| {
        collection.id == *collection_id
            && collection.space_id.as_str() == FIXTURE_SPACE
            && collection
                .member_user_id
                .as_ref()
                .is_none_or(|member| member.as_str() == FIXTURE_USER)
    })
}

/// TS `requireVisibleCollection`: missing -> NOT_FOUND; archived ->
/// BAD_REQUEST unless `allow_archived`.
fn require_collection(
    inner: &Inner,
    collection_id: &Id,
    allow_archived: bool,
) -> Result<usize, RpcError> {
    let idx = collection_visible(inner, collection_id)
        .ok_or_else(|| not_found("Collection not found"))?;
    if !allow_archived && inner.collections[idx].archived_at.is_some() {
        return Err(bad_request("Collection is archived"));
    }
    Ok(idx)
}

fn collection_dto(inner: &Inner, idx: usize, with_counts: bool) -> Collection {
    let mut dto = inner.collections[idx].clone();
    if with_counts {
        let id = dto.id.clone();
        dto.record_count = Some(
            inner
                .records
                .iter()
                .filter(|record| record.collection_id == id && record.archived_at.is_none())
                .count() as i64,
        );
        dto.pinned = Some(
            inner
                .pins
                .iter()
                .any(|pin| pin.collection_id.as_ref() == Some(&id)),
        );
    }
    dto
}

/// TS `defaultViewsForFields`: table, board-by-first-select, list.
fn default_views_for_fields(fields: &[CollectionField]) -> Vec<CollectionView> {
    let mut views = vec![CollectionView {
        id: "table".into(),
        name: "Table".into(),
        view_type: CollectionViewType::Table,
        group_by_field_id: None,
        sort_by_field_id: None,
        sort_direction: None,
        visible_field_ids: None,
    }];
    if let Some(select) = fields
        .iter()
        .find(|field| field.field_type == CollectionFieldType::Select)
    {
        views.push(CollectionView {
            id: "board".into(),
            name: "Board".into(),
            view_type: CollectionViewType::Board,
            group_by_field_id: Some(select.id.clone()),
            sort_by_field_id: None,
            sort_direction: None,
            visible_field_ids: None,
        });
    }
    views.push(CollectionView {
        id: "list".into(),
        name: "List".into(),
        view_type: CollectionViewType::List,
        group_by_field_id: None,
        sort_by_field_id: None,
        sort_direction: None,
        visible_field_ids: None,
    });
    views
}

/// `collections.list`: visible collections, newest update first, with
/// record counts and pin flags (TS `listCollections`).
fn collections_list(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: CollectionsListInput = if input.is_null() {
        CollectionsListInput::default()
    } else {
        parse(input, "collections.list")?
    };
    let include_archived = parsed.include_archived.unwrap_or(false);
    let mut indexes: Vec<usize> = inner
        .collections
        .iter()
        .enumerate()
        .filter(|(_, collection)| {
            collection.space_id.as_str() == FIXTURE_SPACE
                && collection
                    .member_user_id
                    .as_ref()
                    .is_none_or(|member| member.as_str() == FIXTURE_USER)
                && (include_archived || collection.archived_at.is_none())
        })
        .map(|(idx, _)| idx)
        .collect();
    indexes.sort_by(|a, b| {
        inner.collections[*b]
            .updated_at
            .as_str()
            .cmp(inner.collections[*a].updated_at.as_str())
    });
    let rows: Vec<Collection> = indexes
        .iter()
        .map(|idx| collection_dto(inner, *idx, true))
        .collect();
    Ok(to_value(rows))
}

/// `collections.get`.
fn collections_get(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: CollectionIdInput = parse(input, "collections.get")?;
    let idx = collection_visible(inner, &parsed.collection_id)
        .ok_or_else(|| not_found("Collection not found"))?;
    Ok(to_value(collection_dto(inner, idx, true)))
}

/// `collections.create`: kind uniqueness per (Space, member) is a
/// CONFLICT in TS; default views fill in when none are given.
fn collections_create(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: CreateCollectionInput = parse(input, "collections.create")?;
    let name = parsed.name.trim();
    if name.is_empty() || name.chars().count() > COLLECTION_NAME_MAX_LENGTH {
        return Err(bad_request("collections.create input is invalid: name"));
    }
    if parsed.fields.is_empty() || parsed.fields.len() > 60 {
        return Err(bad_request("collections.create input is invalid: fields"));
    }
    if parsed.views.as_ref().is_some_and(|views| views.len() > 20) {
        return Err(bad_request("collections.create input is invalid: views"));
    }
    let member_user_id = if parsed.member_only.unwrap_or(false) {
        Some(sid(FIXTURE_USER))
    } else {
        None
    };
    let kind = parsed.kind.clone().flatten();
    if let Some(kind_value) = &kind {
        let clash = inner.collections.iter().any(|collection| {
            collection.space_id.as_str() == FIXTURE_SPACE
                && collection.kind.as_ref() == Some(kind_value)
                && collection.member_user_id == member_user_id
        });
        if clash {
            return Err(conflict("A collection with this kind already exists"));
        }
    }
    let views = match &parsed.views {
        Some(views) if !views.is_empty() => views.clone(),
        _ => default_views_for_fields(&parsed.fields),
    };
    inner.next_collection += 1;
    let now = now_iso();
    let collection = Collection {
        id: sid(&format!("collection_new_{}", inner.next_collection)),
        space_id: sid(FIXTURE_SPACE),
        name: name.to_owned(),
        icon: parsed.icon.clone().flatten(),
        icon_color: parsed.icon_color.flatten(),
        created_by_bot_id: None,
        created_by_user_id: Some(sid(FIXTURE_USER)),
        member_user_id,
        kind,
        fields: parsed.fields,
        views,
        archived_at: None,
        created_at: now.clone(),
        updated_at: now,
        record_count: Some(0),
        pinned: Some(false),
    };
    let idx = inner.collections.len();
    inner.collections.push(collection);
    Ok(to_value(collection_dto(inner, idx, true)))
}

/// `collections.update`: patch only the provided fields; archived
/// collections refuse writes (TS `requireVisibleCollection` forWrite).
fn collections_update(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: UpdateCollectionInput = parse(input, "collections.update")?;
    let idx = require_collection(inner, &parsed.collection_id, false)?;
    if let Some(name) = &parsed.name {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.chars().count() > COLLECTION_NAME_MAX_LENGTH {
            return Err(bad_request("collections.update input is invalid: name"));
        }
        inner.collections[idx].name = trimmed.to_owned();
    }
    if let Some(fields) = &parsed.fields {
        if fields.is_empty() || fields.len() > 60 {
            return Err(bad_request("collections.update input is invalid: fields"));
        }
        inner.collections[idx].fields = fields.clone();
    }
    if let Some(views) = &parsed.views {
        if views.len() > 20 {
            return Err(bad_request("collections.update input is invalid: views"));
        }
        inner.collections[idx].views = views.clone();
    }
    if let Some(icon) = &parsed.icon {
        inner.collections[idx].icon = icon.clone();
    }
    if let Some(icon_color) = &parsed.icon_color {
        inner.collections[idx].icon_color = *icon_color;
    }
    inner.collections[idx].updated_at = now_iso();
    Ok(to_value(collection_dto(inner, idx, true)))
}

/// `collections.archive`: the system calendar collection cannot be
/// archived; archiving drops its sidebar pins (TS `archiveCollection`).
fn collections_archive(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: CollectionArchiveInput = parse(input, "collections.archive")?;
    let idx = require_collection(inner, &parsed.collection_id, true)?;
    let archived = parsed.archived.unwrap_or(true);
    if archived && inner.collections[idx].kind.as_deref() == Some(CALENDAR_COLLECTION_KIND) {
        return Err(bad_request("System calendar collection cannot be archived"));
    }
    let now = now_iso();
    inner.collections[idx].archived_at = if archived { Some(now.clone()) } else { None };
    inner.collections[idx].updated_at = now;
    if archived {
        let collection_id = inner.collections[idx].id.clone();
        inner
            .pins
            .retain(|pin| pin.collection_id.as_ref() != Some(&collection_id));
    }
    Ok(to_value(collection_dto(inner, idx, true)))
}

/// TS `normalizeCollectionRecordKey`.
fn normalize_record_key(
    key: &CollectionRecordKeyInput,
) -> Result<CollectionRecordKeyInput, RpcError> {
    let raw = key.value.trim();
    let value = match key.kind {
        CollectionRecordKeyKind::Email => raw.to_lowercase(),
        CollectionRecordKeyKind::Domain => {
            let lower = raw.to_lowercase();
            let stripped = lower
                .strip_prefix("https://")
                .or_else(|| lower.strip_prefix("http://"))
                .unwrap_or(&lower);
            let stripped = stripped.strip_prefix("www.").unwrap_or(stripped);
            stripped.split('/').next().unwrap_or(stripped).to_owned()
        }
        CollectionRecordKeyKind::Handle => raw.trim_start_matches('@').to_lowercase(),
        CollectionRecordKeyKind::Phone => raw
            .chars()
            .filter(|c| !matches!(c, ' ' | '(' | ')' | '.' | '-'))
            .collect(),
        CollectionRecordKeyKind::Source => raw.to_owned(),
    };
    if value.is_empty() {
        let wire = match key.kind {
            CollectionRecordKeyKind::Email => "email",
            CollectionRecordKeyKind::Phone => "phone",
            CollectionRecordKeyKind::Domain => "domain",
            CollectionRecordKeyKind::Handle => "handle",
            CollectionRecordKeyKind::Source => "source",
        };
        return Err(bad_request(format!("Invalid {wire} key value")));
    }
    Ok(CollectionRecordKeyInput {
        kind: key.kind,
        value,
    })
}

fn record_display_title(fields: &[CollectionField], values: &BTreeMap<String, Value>) -> String {
    let mut candidates: Vec<Option<&Value>> = vec![];
    if let Some(primary) = fields.iter().find(|field| field.primary == Some(true)) {
        candidates.push(values.get(&primary.id));
    }
    candidates.push(values.get("title"));
    candidates.push(values.get("name"));
    for field in fields
        .iter()
        .filter(|field| field.field_type == CollectionFieldType::Text)
    {
        candidates.push(values.get(&field.id));
    }
    for candidate in candidates.into_iter().flatten() {
        if let Value::String(text) = candidate {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "Untitled".to_owned()
}

fn record_matches_query(record: &RecordRow, query_lower: &str) -> bool {
    let in_text = |value: &Value| match value {
        Value::String(text) => text.to_lowercase().contains(query_lower),
        Value::Array(items) => items.iter().any(
            |item| matches!(item, Value::String(text) if text.to_lowercase().contains(query_lower)),
        ),
        _ => false,
    };
    record.values.values().any(in_text)
        || record
            .keys
            .iter()
            .any(|key| key.value.to_lowercase().contains(query_lower))
}

/// `collections/records/list`: newest update first; query matches
/// string values, string array items, and keys (TS `recordMatchesQuery`).
fn records_list(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: ListCollectionRecordsInput = parse(input, "collections/records/list")?;
    if parsed
        .limit
        .is_some_and(|limit| !(1..=500).contains(&limit))
    {
        return Err(bad_request(
            "collections/records/list input is invalid: limit",
        ));
    }
    require_collection(inner, &parsed.collection_id, false)?;
    let limit = parsed.limit.unwrap_or(200) as usize;
    let include_archived = parsed.include_archived.unwrap_or(false);
    let query = parsed
        .query
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let query_lower = query.map(|text| text.to_lowercase());
    let mut rows: Vec<&RecordRow> = inner
        .records
        .iter()
        .filter(|record| {
            record.collection_id == parsed.collection_id
                && record.space_id.as_str() == FIXTURE_SPACE
                && (include_archived || record.archived_at.is_none())
        })
        .collect();
    rows.sort_by(|a, b| {
        b.updated_at
            .as_str()
            .cmp(a.updated_at.as_str())
            .then_with(|| b.id.as_str().cmp(a.id.as_str()))
    });
    if let Some(query_lower) = &query_lower {
        rows.retain(|record| record_matches_query(record, query_lower));
    }
    rows.truncate(limit);
    // TS orders stored keys by (kind, value) on read.
    let dtos: Vec<CollectionRecord> = rows
        .into_iter()
        .map(|record| {
            let mut dto = record.to_dto();
            dto.keys.sort_by(|a, b| {
                format!("{a:?}")
                    .cmp(&format!("{b:?}"))
                    .then_with(|| a.value.cmp(&b.value))
            });
            dto
        })
        .collect();
    Ok(to_value(dtos))
}

fn find_record_mut<'a>(
    inner: &'a mut Inner,
    collection_id: &Id,
    record_id: &Id,
) -> Result<&'a mut RecordRow, RpcError> {
    inner
        .records
        .iter_mut()
        .find(|record| record.collection_id == *collection_id && record.id == *record_id)
        .ok_or_else(|| not_found("Record not found"))
}

/// `collections/records/save` (TS `saveCollectionRecord`): strip
/// calendar/relation keys from values, normalize+dedup keys, update by
/// id or by key match (merging values), else create; then replace keys
/// and relations per the write rules.
fn records_save(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: SaveCollectionRecordInput = parse(input, "collections/records/save")?;
    let collection_idx = require_collection(inner, &parsed.collection_id, false)?;
    let fields = inner.collections[collection_idx].fields.clone();
    let relation_field_ids: HashSet<String> = fields
        .iter()
        .filter(|field| field.field_type == CollectionFieldType::Relation)
        .map(|field| field.id.clone())
        .collect();
    let sanitized: BTreeMap<String, Value> = parsed
        .values
        .iter()
        .filter(|(key, _)| {
            key.as_str() != "startsAt"
                && key.as_str() != "endsAt"
                && key.as_str() != "allDay"
                && !relation_field_ids.contains(key.as_str())
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let raw_keys = parsed.keys.clone().unwrap_or_default();
    if raw_keys.len() > 50 {
        return Err(bad_request(
            "collections/records/save input is invalid: keys",
        ));
    }
    let mut deduped_keys: Vec<CollectionRecordKeyInput> = Vec::new();
    for key in &raw_keys {
        let normalized = normalize_record_key(key)?;
        if !deduped_keys.contains(&normalized) {
            deduped_keys.push(normalized);
        }
    }
    // Resolve the target record (explicit id, else key match).
    let mut matched_by_key = false;
    let target_id: Option<Id> = match &parsed.record_id {
        Some(record_id) => Some(record_id.clone()),
        None => {
            let mut found = None;
            for record in &inner.records {
                if record.collection_id == parsed.collection_id
                    && record.keys.iter().any(|owned| deduped_keys.contains(owned))
                {
                    found = Some(record.id.clone());
                    break;
                }
            }
            matched_by_key = found.is_some();
            found
        }
    };
    let target_id = match target_id {
        Some(record_id) => {
            let record = find_record_mut(inner, &parsed.collection_id, &record_id)?;
            let next_starts = match &parsed.starts_at {
                Some(value) => value.clone(),
                None => record.starts_at.clone(),
            };
            let next_ends = match &parsed.ends_at {
                Some(value) => value.clone(),
                None => record.ends_at.clone(),
            };
            if let (Some(starts), Some(ends)) = (&next_starts, &next_ends)
                && ends.as_str() < starts.as_str()
            {
                // IsoDate strings compare chronologically at equal offsets; parse to be exact.
                if ends.to_chrono() < starts.to_chrono() {
                    return Err(bad_request("End date must not precede start date"));
                }
            }
            for (key, value) in &sanitized {
                record.values.insert(key.clone(), value.clone());
            }
            if parsed.starts_at.is_some() {
                record.starts_at = next_starts;
            }
            if parsed.ends_at.is_some() {
                record.ends_at = next_ends;
            }
            if let Some(all_day) = parsed.all_day {
                record.all_day = all_day;
            }
            if matched_by_key || parsed.unarchive.unwrap_or(false) {
                record.archived_at = None;
            }
            record.updated_at = now_iso();
            record.id.clone()
        }
        None => {
            let next_starts = parsed.starts_at.clone().flatten();
            let next_ends = parsed.ends_at.clone().flatten();
            if let (Some(starts), Some(ends)) = (&next_starts, &next_ends)
                && ends.to_chrono() < starts.to_chrono()
            {
                return Err(bad_request("End date must not precede start date"));
            }
            inner.next_record += 1;
            let now = now_iso();
            let record = RecordRow {
                id: sid(&format!("record_new_{}", inner.next_record)),
                collection_id: parsed.collection_id.clone(),
                space_id: sid(FIXTURE_SPACE),
                values: sanitized.clone(),
                starts_at: next_starts,
                ends_at: next_ends,
                all_day: parsed.all_day.unwrap_or(false),
                keys: vec![],
                created_by_bot_id: None,
                created_by_user_id: Some(sid(FIXTURE_USER)),
                archived_at: None,
                created_at: now.clone(),
                updated_at: now,
            };
            let id = record.id.clone();
            inner.records.push(record);
            id
        }
    };
    apply_record_keys(inner, &parsed, &target_id, matched_by_key, &deduped_keys)?;
    apply_record_relations(inner, &parsed, &target_id, &fields)?;
    let record = inner
        .records
        .iter()
        .find(|record| record.id == target_id)
        .expect("saved record exists");
    Ok(to_value(record.to_dto()))
}

/// Key write rules (TS save): explicit-id saves replace the key set;
/// key-matched saves only add new keys; a key owned by another record
/// in the collection is a CONFLICT. No `keys` field leaves keys alone.
fn apply_record_keys(
    inner: &mut Inner,
    parsed: &SaveCollectionRecordInput,
    target_id: &Id,
    matched_by_key: bool,
    deduped_keys: &[CollectionRecordKeyInput],
) -> Result<(), RpcError> {
    if parsed.keys.is_none() {
        return Ok(());
    }
    let replace = parsed.record_id.is_some();
    let to_insert: Vec<CollectionRecordKeyInput> = if replace {
        deduped_keys.to_vec()
    } else if matched_by_key {
        // CollectionRecordKeyInput has no Hash/Eq; a Vec scan is fine here.
        let existing: Vec<CollectionRecordKeyInput> = inner
            .records
            .iter()
            .find(|record| record.id == *target_id)
            .map(|record| record.keys.clone())
            .unwrap_or_default();
        deduped_keys
            .iter()
            .filter(|key| !existing.contains(key))
            .cloned()
            .collect()
    } else {
        deduped_keys.to_vec()
    };
    for key in &to_insert {
        let clash = inner.records.iter().any(|record| {
            record.id != *target_id
                && record.collection_id == parsed.collection_id
                && record.space_id.as_str() == FIXTURE_SPACE
                && record.keys.contains(key)
        });
        if clash {
            return Err(conflict("Another record already uses one of these keys"));
        }
    }
    let record = inner
        .records
        .iter_mut()
        .find(|record| record.id == *target_id)
        .expect("saved record exists");
    if replace {
        record.keys = to_insert;
    } else {
        for key in to_insert {
            if !record.keys.contains(&key) {
                record.keys.push(key);
            }
        }
    }
    Ok(())
}

/// Relation write rules (TS save): each field must be a relation
/// field; targets must be live records in the field's target
/// collection (when set) of a live, visible collection. The field's
/// links are replaced (empty clears them).
fn apply_record_relations(
    inner: &mut Inner,
    parsed: &SaveCollectionRecordInput,
    target_id: &Id,
    fields: &[CollectionField],
) -> Result<(), RpcError> {
    let Some(relations) = &parsed.relations else {
        return Ok(());
    };
    for (field_id, target_ids) in relations {
        let Some(field) = fields.iter().find(|field| {
            field.id == *field_id && field.field_type == CollectionFieldType::Relation
        }) else {
            return Err(bad_request(format!(
                "Unknown relation field \"{field_id}\""
            )));
        };
        let mut unique: Vec<Id> = Vec::new();
        for id in target_ids {
            if id != target_id && !unique.contains(id) {
                unique.push(id.clone());
            }
        }
        for target in &unique {
            let valid = inner.records.iter().any(|record| {
                record.id == *target
                    && record.space_id.as_str() == FIXTURE_SPACE
                    && record.archived_at.is_none()
                    && field
                        .target_collection_id
                        .as_ref()
                        .is_none_or(|expected| record.collection_id == *expected)
                    && collection_visible(inner, &record.collection_id)
                        .is_some_and(|idx| inner.collections[idx].archived_at.is_none())
            });
            if !valid {
                return Err(bad_request(format!(
                    "One or more linked records for \"{}\" are invalid",
                    field.name
                )));
            }
        }
        inner.relations.retain(|relation| {
            !(relation.from_record_id == *target_id && relation.field_id == *field_id)
        });
        for target in unique {
            inner.relations.push(RelationRow {
                from_record_id: target_id.clone(),
                field_id: field_id.clone(),
                to_record_id: target,
            });
        }
    }
    Ok(())
}

/// `collections/records/archive`.
fn records_archive(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: ArchiveCollectionRecordInput = parse(input, "collections/records/archive")?;
    require_collection(inner, &parsed.collection_id, false)?;
    let record = find_record_mut(inner, &parsed.collection_id, &parsed.record_id)?;
    record.archived_at = if parsed.archived {
        Some(now_iso())
    } else {
        None
    };
    record.updated_at = now_iso();
    Ok(to_value(record.to_dto()))
}

/// `collections/records/relations`: outgoing then incoming links,
/// skipping archived or member-invisible counterparts.
fn records_relations(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: CollectionRecordRefInput = parse(input, "collections/records/relations")?;
    require_collection(inner, &parsed.collection_id, false)?;
    if !inner
        .records
        .iter()
        .any(|record| record.collection_id == parsed.collection_id && record.id == parsed.record_id)
    {
        return Err(not_found("Record not found"));
    }
    let link_for = |record_id: &Id,
                    direction: CollectionRelationDirection|
     -> Option<CollectionRecordRelationLink> {
        let record = inner
            .records
            .iter()
            .find(|record| record.id == *record_id)?;
        if record.archived_at.is_some() {
            return None;
        }
        let collection = inner
            .collections
            .iter()
            .find(|collection| collection.id == record.collection_id)?;
        if collection.archived_at.is_some()
            || collection
                .member_user_id
                .as_ref()
                .is_some_and(|member| member.as_str() != FIXTURE_USER)
        {
            return None;
        }
        Some(CollectionRecordRelationLink {
            field_id: String::new(),
            direction,
            record_id: record.id.clone(),
            collection_id: collection.id.clone(),
            collection_name: collection.name.clone(),
            title: record_display_title(&collection.fields, &record.values),
        })
    };
    let mut links: Vec<CollectionRecordRelationLink> = Vec::new();
    for relation in &inner.relations {
        if relation.from_record_id == parsed.record_id
            && let Some(mut link) = link_for(
                &relation.to_record_id,
                CollectionRelationDirection::Outgoing,
            )
        {
            link.field_id = relation.field_id.clone();
            links.push(link);
        }
    }
    for relation in &inner.relations {
        if relation.to_record_id == parsed.record_id
            && let Some(mut link) = link_for(
                &relation.from_record_id,
                CollectionRelationDirection::Incoming,
            )
        {
            link.field_id = relation.field_id.clone();
            links.push(link);
        }
    }
    Ok(to_value(links))
}

/// `collections/records/activities`: newest activity first, 100 max.
fn records_activities(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: CollectionRecordRefInput = parse(input, "collections/records/activities")?;
    require_collection(inner, &parsed.collection_id, false)?;
    if !inner
        .records
        .iter()
        .any(|record| record.collection_id == parsed.collection_id && record.id == parsed.record_id)
    {
        return Err(not_found("Record not found"));
    }
    let mut rows: Vec<&CollectionRecordActivity> = inner
        .activities
        .iter()
        .filter(|activity| activity.record_id == parsed.record_id && activity.id.as_str() != "")
        .collect();
    rows.sort_by(|a, b| b.occurred_at.as_str().cmp(a.occurred_at.as_str()));
    rows.truncate(100);
    let out: Vec<CollectionRecordActivity> = rows.into_iter().cloned().collect();
    Ok(to_value(out))
}

/// TS `toSidebarPin`: a pin whose page is gone, or whose collection is
/// gone/archived, drops out of every list.
fn pin_to_dto(inner: &Inner, pin: &PinRow) -> Option<SidebarPin> {
    if let Some(page_id) = &pin.page_id {
        let page = inner.pages.get(page_id.as_str())?;
        return Some(SidebarPin {
            id: pin.id.clone(),
            page_id: Some(page_id.clone()),
            collection_id: None,
            position: pin.position,
            created_at: pin.created_at.clone(),
            page: Some(SidebarPinPage {
                id: page.id.clone(),
                title: page.title.clone(),
                icon: page.icon.clone(),
                icon_color: page.icon_color,
                bot_id: page.bot_id.clone(),
                group_id: page.group_id.clone(),
            }),
            collection: None,
        });
    }
    let collection_id = pin.collection_id.as_ref()?;
    let collection = inner
        .collections
        .iter()
        .find(|collection| collection.id == *collection_id && collection.archived_at.is_none())?;
    Some(SidebarPin {
        id: pin.id.clone(),
        page_id: None,
        collection_id: Some(collection_id.clone()),
        position: pin.position,
        created_at: pin.created_at.clone(),
        page: None,
        collection: Some(SidebarPinCollection {
            id: collection.id.clone(),
            name: collection.name.clone(),
            icon: collection.icon.clone(),
            icon_color: collection.icon_color,
            kind: collection.kind.clone(),
        }),
    })
}

fn sorted_pins(inner: &Inner, include_collections: bool) -> Vec<Option<SidebarPin>> {
    let mut pins: Vec<&PinRow> = inner
        .pins
        .iter()
        .filter(|pin| include_collections || pin.page_id.is_some())
        .collect();
    pins.sort_by(|a, b| {
        a.position
            .partial_cmp(&b.position)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.created_at.as_str().cmp(b.created_at.as_str()))
    });
    pins.into_iter().map(|pin| pin_to_dto(inner, pin)).collect()
}

/// `pins/list`: page pins only unless collections are included.
fn pins_list(inner: &Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: PinsListInput = if input.is_null() {
        PinsListInput::default()
    } else {
        parse(input, "pins.list")?
    };
    let include = parsed.include_collections.unwrap_or(false);
    let rows: Vec<SidebarPin> = sorted_pins(inner, include).into_iter().flatten().collect();
    Ok(to_value(rows))
}

fn pin_target(parsed: &SidebarPinTargetInput) -> Result<Result<Id, Id>, RpcError> {
    match (&parsed.page_id, &parsed.collection_id) {
        (Some(page), None) => Ok(Ok(page.clone())),
        (None, Some(collection)) => Ok(Err(collection.clone())),
        _ => Err(bad_request("Provide either pageId or collectionId")),
    }
}

fn next_pin_position(inner: &Inner) -> f64 {
    inner
        .pins
        .iter()
        .map(|pin| pin.position)
        .fold(0.0_f64, f64::max)
        + POSITION_STEP
}

/// `pins/pin`: idempotent; positions step by 1024 past the last pin;
/// at most 200 pins (TS `pinSidebarTarget`).
fn pins_pin(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: SidebarPinTargetInput = parse(input, "pins.pin")?;
    match pin_target(&parsed)? {
        Ok(page_id) => {
            let page = inner
                .pages
                .get(page_id.as_str())
                .ok_or_else(|| not_found("Item not found"))?;
            let _ = page;
            if let Some(existing) = inner
                .pins
                .iter()
                .find(|pin| pin.page_id.as_ref() == Some(&page_id))
            {
                let dto = pin_to_dto(inner, existing).ok_or_else(|| not_found("Page not found"))?;
                return Ok(to_value(dto));
            }
            if inner.pins.len() >= MAX_SIDEBAR_PINS {
                return Err(bad_request("At most 200 sidebar pins are allowed"));
            }
            inner.next_pin += 1;
            let pin = PinRow {
                id: sid(&format!("pin_new_{}", inner.next_pin)),
                page_id: Some(page_id.clone()),
                collection_id: None,
                position: next_pin_position(inner),
                created_at: now_iso(),
            };
            let dto_probe = PinRow { ..pin.clone() };
            inner.pins.push(pin);
            if let Some(page) = inner.pages.get_mut(page_id.as_str()) {
                page.pinned = true;
            }
            let dto = pin_to_dto(inner, &dto_probe).ok_or_else(|| not_found("Page not found"))?;
            Ok(to_value(dto))
        }
        Err(collection_id) => {
            let idx = collection_visible(inner, &collection_id)
                .filter(|idx| inner.collections[*idx].archived_at.is_none())
                .ok_or_else(|| not_found("Collection not found"))?;
            let _ = idx;
            if let Some(existing) = inner
                .pins
                .iter()
                .find(|pin| pin.collection_id.as_ref() == Some(&collection_id))
            {
                let dto =
                    pin_to_dto(inner, existing).ok_or_else(|| not_found("Collection not found"))?;
                return Ok(to_value(dto));
            }
            if inner.pins.len() >= MAX_SIDEBAR_PINS {
                return Err(bad_request("At most 200 sidebar pins are allowed"));
            }
            inner.next_pin += 1;
            let pin = PinRow {
                id: sid(&format!("pin_new_{}", inner.next_pin)),
                page_id: None,
                collection_id: Some(collection_id.clone()),
                position: next_pin_position(inner),
                created_at: now_iso(),
            };
            let dto_probe = pin.clone();
            inner.pins.push(pin);
            let dto =
                pin_to_dto(inner, &dto_probe).ok_or_else(|| not_found("Collection not found"))?;
            Ok(to_value(dto))
        }
    }
}

/// `pins/unpin`: removes the pin if present and always answers ok.
fn pins_unpin(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: SidebarPinTargetInput = parse(input, "pins.unpin")?;
    match pin_target(&parsed)? {
        Ok(page_id) => {
            inner
                .pins
                .retain(|pin| pin.page_id.as_ref() != Some(&page_id));
            if let Some(page) = inner.pages.get_mut(page_id.as_str()) {
                page.pinned = false;
            }
        }
        Err(collection_id) => {
            inner
                .pins
                .retain(|pin| pin.collection_id.as_ref() != Some(&collection_id));
        }
    }
    Ok(to_value(OkOutput { ok: true }))
}

/// `pins/reorder`: slots become `(index + 1) * 1024`; duplicates and
/// unknown ids are BAD_REQUEST. Returns the full pin list.
fn pins_reorder(inner: &mut Inner, input: &Value) -> Result<Value, RpcError> {
    let parsed: PinsReorderInput = parse(input, "pins.reorder")?;
    if parsed.pin_ids.is_empty() || parsed.pin_ids.len() > 200 {
        return Err(bad_request("pins.reorder input is invalid: pinIds"));
    }
    let unique: HashSet<&Id> = parsed.pin_ids.iter().collect();
    if unique.len() != parsed.pin_ids.len() {
        return Err(bad_request("Duplicate pin id in order"));
    }
    if parsed
        .pin_ids
        .iter()
        .any(|id| !inner.pins.iter().any(|pin| pin.id == *id))
    {
        return Err(bad_request("Pin not found in this Space"));
    }
    for (index, id) in parsed.pin_ids.iter().enumerate() {
        if let Some(pin) = inner.pins.iter_mut().find(|pin| pin.id == *id) {
            pin.position = (index + 1) as f64 * POSITION_STEP;
        }
    }
    let rows: Vec<SidebarPin> = sorted_pins(inner, true).into_iter().flatten().collect();
    Ok(to_value(rows))
}

fn procedure_route(
    domain: &'static str,
    procedure: &'static str,
) -> MethodRouter<Arc<Artifacts2Store>> {
    post(
        move |State(store): State<Arc<Artifacts2Store>>, body: Bytes| async move {
            handle_envelope(&store, domain, procedure, body)
        },
    )
}

fn handle_envelope(
    store: &Arc<Artifacts2Store>,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    match store.dispatch(domain, procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

pub(crate) fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// Router for the artifacts2 procedures with a freshly seeded store.
pub fn router() -> Router {
    router_with_store(Arc::new(Artifacts2Store::new_seeded()))
}

/// Postgres-backed artifacts router without an auth middleware layer.
pub fn router_pg(pool: sqlx::PgPool) -> Router {
    crate::artifacts_pg::router_with_guard(pool, None)
}

/// Postgres-backed artifacts router protected by the signed-in session guard.
pub fn router_with_guard_pg(
    pool: sqlx::PgPool,
    guard: crate::auth_guard::SignedInGuard,
) -> Router {
    crate::artifacts_pg::router_with_guard(pool, Some(guard))
}

/// Router over a caller-supplied store (tests, future Postgres swap).
pub fn router_with_store(store: Arc<Artifacts2Store>) -> Router {
    Router::new()
        .route("/rpc/artifacts/list", procedure_route("artifacts", "list"))
        .route(
            "/rpc/artifacts/listSpace",
            procedure_route("artifacts", "listSpace"),
        )
        .route(
            "/rpc/artifacts/listVersions",
            procedure_route("artifacts", "listVersions"),
        )
        .route(
            "/rpc/artifacts/create",
            procedure_route("artifacts", "create"),
        )
        .route("/rpc/artifacts/get", procedure_route("artifacts", "get"))
        .route(
            "/rpc/artifacts/getById",
            procedure_route("artifacts", "getById"),
        )
        .route(
            "/rpc/artifacts/markUp",
            procedure_route("artifacts", "markUp"),
        )
        .route(
            "/rpc/artifacts/remove",
            procedure_route("artifacts", "remove"),
        )
        .route(
            "/rpc/collections/list",
            procedure_route("collections", "list"),
        )
        .route(
            "/rpc/collections/get",
            procedure_route("collections", "get"),
        )
        .route(
            "/rpc/collections/create",
            procedure_route("collections", "create"),
        )
        .route(
            "/rpc/collections/update",
            procedure_route("collections", "update"),
        )
        .route(
            "/rpc/collections/archive",
            procedure_route("collections", "archive"),
        )
        .route(
            "/rpc/collections/records/list",
            procedure_route("collections", "records/list"),
        )
        .route(
            "/rpc/collections/records/save",
            procedure_route("collections", "records/save"),
        )
        .route(
            "/rpc/collections/records/archive",
            procedure_route("collections", "records/archive"),
        )
        .route(
            "/rpc/collections/records/relations",
            procedure_route("collections", "records/relations"),
        )
        .route(
            "/rpc/collections/records/activities",
            procedure_route("collections", "records/activities"),
        )
        .route("/rpc/pins/list", procedure_route("pins", "list"))
        .route("/rpc/pins/pin", procedure_route("pins", "pin"))
        .route("/rpc/pins/unpin", procedure_route("pins", "unpin"))
        .route("/rpc/pins/reorder", procedure_route("pins", "reorder"))
        .with_state(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn store() -> Artifacts2Store {
        Artifacts2Store::new_seeded()
    }

    fn call(
        store: &Artifacts2Store,
        domain: &str,
        procedure: &str,
        input: Value,
    ) -> Result<Value, RpcError> {
        store.dispatch(domain, procedure, &input)
    }

    const HELLO_B64: &str = "aGVsbG8=";

    #[test]
    fn artifact_create_get_versions_round_trip() {
        let store = store();
        let created = call(
            &store,
            "artifacts",
            "create",
            json!({
                "botId": "bot_fixture_chief",
                "name": "notes.txt",
                "mimeType": "text/plain",
                "contentBase64": HELLO_B64,
                "description": "  padded  "
            }),
        )
        .unwrap();
        assert_eq!(created["name"], "notes.txt");
        assert_eq!(created["size"], 5);
        assert_eq!(created["version"], 1);
        assert_eq!(created["description"], "padded");
        let id = created["id"].as_str().unwrap().to_owned();

        let fetched = call(
            &store,
            "artifacts",
            "get",
            json!({
                "botId": "bot_fixture_chief", "artifactId": id
            }),
        )
        .unwrap();
        assert_eq!(fetched["contentBase64"], HELLO_B64);
        assert_eq!(fetched["id"], id);

        // Same name + target becomes version 2 of the same family.
        let v2 = call(
            &store,
            "artifacts",
            "create",
            json!({
                "botId": "bot_fixture_chief",
                "name": "notes.txt",
                "mimeType": "text/plain",
                "contentBase64": "d29ybGQh"
            }),
        )
        .unwrap();
        assert_eq!(v2["version"], 2);
        let versions = call(&store, "artifacts", "listVersions", json!({"familyId": id})).unwrap();
        let versions = versions.as_array().unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0]["version"], 2);
        assert_eq!(versions[1]["version"], 1);

        let listed = call(
            &store,
            "artifacts",
            "listSpace",
            json!({
                "botId": "bot_fixture_chief", "limit": 60
            }),
        )
        .unwrap();
        let items = listed["items"].as_array().unwrap();
        let notes = items
            .iter()
            .find(|item| item["name"] == "notes.txt")
            .unwrap();
        assert_eq!(notes["id"], id);
        assert_eq!(notes["versionCount"], 2);
        assert_eq!(notes["version"], 2);

        // Bot-scoped list returns both versions, unscoped get works too.
        let bot_list = call(
            &store,
            "artifacts",
            "list",
            json!({"botId": "bot_fixture_chief"}),
        )
        .unwrap();
        assert!(
            bot_list
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == id)
        );
        let by_id = call(&store, "artifacts", "getById", json!({"artifactId": id})).unwrap();
        assert_eq!(by_id["contentBase64"], HELLO_B64);
    }

    #[test]
    fn artifact_create_validation_and_nonce_replay() {
        let store = store();
        for (label, input) in [
            (
                "neither target",
                json!({"name": "a.txt", "mimeType": "text/plain", "contentBase64": HELLO_B64}),
            ),
            (
                "both targets",
                json!({"botId": "b1", "groupId": "g1", "name": "a.txt", "mimeType": "text/plain", "contentBase64": HELLO_B64}),
            ),
            (
                "blank name",
                json!({"botId": "b1", "name": "  ", "mimeType": "text/plain", "contentBase64": HELLO_B64}),
            ),
            (
                "bad base64",
                json!({"botId": "b1", "name": "a.txt", "mimeType": "text/plain", "contentBase64": "!!not-base64!!"}),
            ),
            (
                "empty mime",
                json!({"botId": "b1", "name": "a.txt", "mimeType": "", "contentBase64": HELLO_B64}),
            ),
            (
                "long description",
                json!({"botId": "b1", "name": "a.txt", "mimeType": "text/plain", "contentBase64": HELLO_B64, "description": "x".repeat(281)}),
            ),
            (
                "nul nonce",
                json!({"botId": "b1", "name": "a.txt", "mimeType": "text/plain", "contentBase64": HELLO_B64, "clientNonce": "bad\u{0}nonce"}),
            ),
        ] {
            let err = call(&store, "artifacts", "create", input).unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "{label}: {err:?}");
            assert_eq!(err.status, 400, "{label}");
        }
        let first = call(
            &store,
            "artifacts",
            "create",
            json!({
                "botId": "bot_fixture_chief", "name": "once.txt", "mimeType": "text/plain",
                "contentBase64": HELLO_B64, "clientNonce": "nonce-1"
            }),
        )
        .unwrap();
        let replay = call(
            &store,
            "artifacts",
            "create",
            json!({
                "botId": "bot_fixture_chief", "name": "once.txt", "mimeType": "text/plain",
                "contentBase64": HELLO_B64, "clientNonce": "nonce-1"
            }),
        )
        .unwrap();
        assert_eq!(replay["id"], first["id"]);
        // The same nonce aimed at another chat is refused.
        let err = call(
            &store,
            "artifacts",
            "create",
            json!({
                "botId": "bot_fixture_helper", "name": "once.txt", "mimeType": "text/plain",
                "contentBase64": HELLO_B64, "clientNonce": "nonce-1"
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.status, 404);
    }

    #[test]
    fn artifact_list_space_cursor_made_by_bots_and_remove() {
        let store = store();
        let bots_only = call(
            &store,
            "artifacts",
            "listSpace",
            json!({"madeByBots": true}),
        )
        .unwrap();
        let items = bots_only["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "output.log");

        let page1 = call(&store, "artifacts", "listSpace", json!({"limit": 2})).unwrap();
        assert_eq!(page1["items"].as_array().unwrap().len(), 2);
        let cursor = page1["nextCursor"].as_str().unwrap().to_owned();
        assert!(cursor.starts_with("v1."), "{cursor}");
        let page2 = call(
            &store,
            "artifacts",
            "listSpace",
            json!({"limit": 2, "cursor": cursor}),
        )
        .unwrap();
        assert_eq!(page2["nextCursor"], Value::Null);
        let mut seen: Vec<String> = page1["items"]
            .as_array()
            .unwrap()
            .iter()
            .chain(page2["items"].as_array().unwrap().iter())
            .map(|item| item["name"].as_str().unwrap().to_owned())
            .collect();
        seen.sort();
        // Three families seeded, newest first across the two pages.
        assert_eq!(seen, vec!["output.log", "photo.png", "report.txt"]);

        for bad_cursor in ["nope", "v1.not-base64!!"] {
            let err = call(
                &store,
                "artifacts",
                "listSpace",
                json!({"cursor": bad_cursor}),
            )
            .unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "{bad_cursor}");
            assert!(err.message.contains("cursor"), "{err:?}");
        }

        let removed = call(
            &store,
            "artifacts",
            "remove",
            json!({"artifactId": "artifact_fixture_report"}),
        )
        .unwrap();
        assert_eq!(removed["ok"], true);
        let err = call(
            &store,
            "artifacts",
            "listVersions",
            json!({"familyId": "artifact_fixture_report"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let err = call(
            &store,
            "artifacts",
            "remove",
            json!({"artifactId": "artifact_missing"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn artifact_markup_validation_copy_and_replay() {
        let store = store();
        let marked = call(&store, "artifacts", "markUp", json!({
            "botId": "bot_fixture_chief",
            "artifactId": "artifact_fixture_photo",
            "marks": [{"kind": "pin", "at": [0.5, 0.25]}, {"kind": "stroke", "points": [[0.1, 0.1], [0.4, 0.4]]}],
            "clientNonce": "markup-1"
        })).unwrap();
        assert_eq!(marked["name"], "photo-marked.png");
        assert_eq!(marked["version"], 1);
        let replay = call(
            &store,
            "artifacts",
            "markUp",
            json!({
                "botId": "bot_fixture_chief",
                "artifactId": "artifact_fixture_photo",
                "marks": [{"kind": "pin", "at": [0.5, 0.25]}],
                "clientNonce": "markup-1"
            }),
        )
        .unwrap();
        assert_eq!(replay["id"], marked["id"]);

        for (label, input) in [
            (
                "empty marks",
                json!({"botId": "bot_fixture_chief", "artifactId": "artifact_fixture_photo", "marks": [], "clientNonce": "m2"}),
            ),
            (
                "point out of range",
                json!({"botId": "bot_fixture_chief", "artifactId": "artifact_fixture_photo", "marks": [{"kind": "pin", "at": [1.5, 0.5]}], "clientNonce": "m3"}),
            ),
            (
                "short stroke",
                json!({"botId": "bot_fixture_chief", "artifactId": "artifact_fixture_photo", "marks": [{"kind": "stroke", "points": [[0.5, 0.5]]}], "clientNonce": "m4"}),
            ),
            (
                "non-picture",
                json!({"botId": "bot_fixture_chief", "artifactId": "artifact_fixture_report", "marks": [{"kind": "pin", "at": [0.5, 0.5]}], "clientNonce": "m5"}),
            ),
        ] {
            let err = call(&store, "artifacts", "markUp", input).unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "{label}: {err:?}");
        }
        // Wrong scope reads as missing.
        let err = call(
            &store,
            "artifacts",
            "get",
            json!({
                "botId": "bot_fixture_helper", "artifactId": "artifact_fixture_photo"
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn collection_crud_round_trip_and_archive_rules() {
        let store = store();
        let created = call(&store, "collections", "create", json!({
            "name": "Deals",
            "fields": [
                {"id": "title", "name": "Title", "type": "text", "primary": true, "required": true},
                {"id": "stage", "name": "Stage", "type": "select", "options": [{"id": "open", "label": "Open"}]}
            ]
        })).unwrap();
        assert_eq!(created["recordCount"], 0);
        assert_eq!(created["pinned"], false);
        let views = created["views"].as_array().unwrap();
        assert_eq!(views.len(), 3);
        assert_eq!(views[1]["type"], "board");
        assert_eq!(views[1]["groupByFieldId"], "stage");
        let id = created["id"].as_str().unwrap().to_owned();

        let fetched = call(&store, "collections", "get", json!({"collectionId": id})).unwrap();
        assert_eq!(fetched["name"], "Deals");

        // Icon set then cleared through the nullable patch fields.
        let updated = call(
            &store,
            "collections",
            "update",
            json!({
                "collectionId": id, "icon": "star", "iconColor": "blue"
            }),
        )
        .unwrap();
        assert_eq!(updated["icon"], "star");
        assert_eq!(updated["iconColor"], "blue");
        let cleared = call(
            &store,
            "collections",
            "update",
            json!({
                "collectionId": id, "icon": null, "iconColor": null, "name": "Deals 2"
            }),
        )
        .unwrap();
        assert_eq!(cleared["icon"], Value::Null);
        assert_eq!(cleared["name"], "Deals 2");

        // Validation: blank name, no fields, unknown collection.
        for (label, domain, procedure, input, code) in [
            (
                "blank name",
                "collections",
                "create",
                json!({"name": " ", "fields": [{"id": "t", "name": "T", "type": "text"}]}),
                "BAD_REQUEST",
            ),
            (
                "no fields",
                "collections",
                "create",
                json!({"name": "X", "fields": []}),
                "BAD_REQUEST",
            ),
            (
                "missing get",
                "collections",
                "get",
                json!({"collectionId": "collection_missing"}),
                "NOT_FOUND",
            ),
        ] {
            let err = call(&store, domain, procedure, input).unwrap_err();
            assert_eq!(err.code, code, "{label}: {err:?}");
        }

        // Duplicate kind conflicts; the calendar kind is taken by the seed.
        let err = call(
            &store,
            "collections",
            "create",
            json!({
                "name": "Cal 2", "kind": "calendar",
                "fields": [{"id": "t", "name": "T", "type": "text"}]
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "CONFLICT");

        // Archive hides from the default list; unarchive restores.
        let archived = call(
            &store,
            "collections",
            "archive",
            json!({"collectionId": id}),
        )
        .unwrap();
        assert_ne!(archived["archivedAt"], Value::Null);
        let listed = call(&store, "collections", "list", json!({})).unwrap();
        assert!(!listed.as_array().unwrap().iter().any(|row| row["id"] == id));
        let with_archived = call(
            &store,
            "collections",
            "list",
            json!({"includeArchived": true}),
        )
        .unwrap();
        assert!(
            with_archived
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == id)
        );
        // Writes to an archived collection refuse.
        let err = call(
            &store,
            "collections",
            "records/save",
            json!({
                "collectionId": id, "values": {"title": "Nope"}
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let restored = call(
            &store,
            "collections",
            "archive",
            json!({
                "collectionId": id, "archived": false
            }),
        )
        .unwrap();
        assert_eq!(restored["archivedAt"], Value::Null);

        // The system calendar collection cannot be archived.
        let err = call(
            &store,
            "collections",
            "archive",
            json!({
                "collectionId": "collection_fixture_calendar"
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(err.message.contains("calendar"), "{err:?}");
    }

    #[test]
    fn collection_records_save_merge_keys_relations() {
        let store = store();
        let contacts = "collection_fixture_contacts";
        // Key-matched save merges into the seeded record and adds a key.
        let merged = call(&store, "collections", "records/save", json!({
            "collectionId": contacts,
            "values": {"notes": "Updated notes", "startsAt": "2099-01-01T00:00:00.000Z", "related": ["record_fixture_2"]},
            "keys": [
                {"kind": "email", "value": " ADA@Example.com "},
                {"kind": "phone", "value": "+1 (555) 010-2030"}
            ]
        })).unwrap();
        assert_eq!(merged["id"], "record_fixture_1");
        assert_eq!(merged["values"]["title"], "Ada Lovelace");
        assert_eq!(merged["values"]["notes"], "Updated notes");
        assert!(
            !merged["values"]
                .as_object()
                .unwrap()
                .contains_key("startsAt")
        );
        assert!(
            !merged["values"]
                .as_object()
                .unwrap()
                .contains_key("related")
        );
        assert!(
            merged["keys"]
                .as_array()
                .unwrap()
                .iter()
                .any(|key| key["value"] == "+15550102030")
        );

        // Explicit-id save owns the key set: reusing Ada's email conflicts.
        let err = call(
            &store,
            "collections",
            "records/save",
            json!({
                "collectionId": contacts,
                "recordId": "record_fixture_2",
                "values": {},
                "keys": [{"kind": "email", "value": "ada@example.com"}]
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        assert!(err.message.contains("keys"), "{err:?}");

        // Date order, unknown relation field, invalid relation target.
        let err = call(
            &store,
            "collections",
            "records/save",
            json!({
                "collectionId": contacts,
                "values": {},
                "startsAt": "2026-02-01T00:00:00.000Z",
                "endsAt": "2026-01-01T00:00:00.000Z"
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(err.message.contains("End date"), "{err:?}");
        let err = call(
            &store,
            "collections",
            "records/save",
            json!({
                "collectionId": contacts,
                "recordId": "record_fixture_1",
                "values": {},
                "relations": {"nosuchfield": ["record_fixture_2"]}
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(err.message.contains("Unknown relation field"), "{err:?}");
        let err = call(
            &store,
            "collections",
            "records/save",
            json!({
                "collectionId": contacts,
                "recordId": "record_fixture_1",
                "values": {},
                "relations": {"related": ["record_missing"]}
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(err.message.contains("invalid"), "{err:?}");

        // Seeded relation lists outgoing for Ada, incoming for Grace.
        let outgoing = call(
            &store,
            "collections",
            "records/relations",
            json!({
                "collectionId": contacts, "recordId": "record_fixture_1"
            }),
        )
        .unwrap();
        let links = outgoing.as_array().unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["direction"], "outgoing");
        assert_eq!(links[0]["title"], "Grace Hopper");
        let incoming = call(
            &store,
            "collections",
            "records/relations",
            json!({
                "collectionId": contacts, "recordId": "record_fixture_2"
            }),
        )
        .unwrap();
        assert_eq!(incoming.as_array().unwrap()[0]["direction"], "incoming");

        // Query search hits values case-insensitively; archive hides records.
        let hits = call(
            &store,
            "collections",
            "records/list",
            json!({
                "collectionId": contacts, "query": "ada"
            }),
        )
        .unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        let archived = call(
            &store,
            "collections",
            "records/archive",
            json!({
                "collectionId": contacts, "recordId": "record_fixture_2"
            }),
        )
        .unwrap();
        assert_ne!(archived["archivedAt"], Value::Null);
        let live = call(
            &store,
            "collections",
            "records/list",
            json!({"collectionId": contacts}),
        )
        .unwrap();
        assert_eq!(live.as_array().unwrap().len(), 1);
        let all = call(
            &store,
            "collections",
            "records/list",
            json!({
                "collectionId": contacts, "includeArchived": true
            }),
        )
        .unwrap();
        assert_eq!(all.as_array().unwrap().len(), 2);
        // Archived counterparts drop out of relations; unarchive restores.
        let after = call(
            &store,
            "collections",
            "records/relations",
            json!({
                "collectionId": contacts, "recordId": "record_fixture_1"
            }),
        )
        .unwrap();
        assert_eq!(after.as_array().unwrap().len(), 0);
        let restored = call(
            &store,
            "collections",
            "records/archive",
            json!({
                "collectionId": contacts, "recordId": "record_fixture_2", "archived": false
            }),
        )
        .unwrap();
        assert_eq!(restored["archivedAt"], Value::Null);

        let activities = call(
            &store,
            "collections",
            "records/activities",
            json!({
                "collectionId": contacts, "recordId": "record_fixture_1"
            }),
        )
        .unwrap();
        assert_eq!(activities.as_array().unwrap().len(), 1);
        assert_eq!(activities[0]["kind"], "source_seen");
        let err = call(
            &store,
            "collections",
            "records/activities",
            json!({
                "collectionId": contacts, "recordId": "record_missing"
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn pins_pin_unpin_reorder_and_ordering() {
        let store = store();
        // Seeded: page pin first; collections only when included.
        let pages_only = call(&store, "pins", "list", json!({})).unwrap();
        assert_eq!(pages_only.as_array().unwrap().len(), 1);
        assert_eq!(pages_only[0]["page"]["title"], "Roadmap");
        let everything = call(&store, "pins", "list", json!({"includeCollections": true})).unwrap();
        assert_eq!(everything.as_array().unwrap().len(), 2);
        assert_eq!(everything[0]["position"], 1024.0);
        assert_eq!(everything[1]["position"], 2048.0);
        assert_eq!(everything[1]["collection"]["name"], "Contacts");

        // Idempotent re-pin returns the existing pin.
        let again = call(&store, "pins", "pin", json!({"pageId": "page_fixture_1"})).unwrap();
        assert_eq!(again["id"], "pin_fixture_1");
        // A new pin lands past the last position.
        let second = call(&store, "pins", "pin", json!({"pageId": "page_fixture_2"})).unwrap();
        assert_eq!(second["position"], 3072.0);
        assert_eq!(second["page"]["title"], "Notes");

        // Validation: both/neither targets, unknown page/collection.
        for (input, code) in [
            (
                json!({"pageId": "page_fixture_1", "collectionId": "collection_fixture_contacts"}),
                "BAD_REQUEST",
            ),
            (json!({}), "BAD_REQUEST"),
            (json!({"pageId": "page_missing"}), "NOT_FOUND"),
            (json!({"collectionId": "collection_missing"}), "NOT_FOUND"),
        ] {
            let err = call(&store, "pins", "pin", input).unwrap_err();
            assert_eq!(err.code, code, "{err:?}");
        }

        // Reorder swaps the order and renumbers positions by 1024s.
        let reordered = call(
            &store,
            "pins",
            "reorder",
            json!({"pinIds": ["pin_fixture_2", "pin_fixture_1", "pin_new_1"]}),
        )
        .unwrap();
        let ids: Vec<String> = reordered
            .as_array()
            .unwrap()
            .iter()
            .map(|pin| pin["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, vec!["pin_fixture_2", "pin_fixture_1", "pin_new_1"]);
        assert_eq!(reordered[0]["position"], 1024.0);
        assert_eq!(reordered[2]["position"], 3072.0);

        for (label, input) in [
            (
                "duplicate",
                json!({"pinIds": ["pin_fixture_1", "pin_fixture_1"]}),
            ),
            ("unknown", json!({"pinIds": ["pin_missing"]})),
            ("empty", json!({"pinIds": []})),
        ] {
            let err = call(&store, "pins", "reorder", input).unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "{label}: {err:?}");
        }

        // Unpin is idempotent and always ok.
        let unpinned = call(&store, "pins", "unpin", json!({"pageId": "page_fixture_2"})).unwrap();
        assert_eq!(unpinned["ok"], true);
        let unpinned = call(&store, "pins", "unpin", json!({"pageId": "page_fixture_2"})).unwrap();
        assert_eq!(unpinned["ok"], true);
        let pages_only = call(&store, "pins", "list", json!({})).unwrap();
        assert_eq!(pages_only.as_array().unwrap().len(), 1);

        // Archiving a collection drops its pin; pinning it then fails.
        call(
            &store,
            "collections",
            "archive",
            json!({"collectionId": "collection_fixture_contacts"}),
        )
        .unwrap();
        let everything = call(&store, "pins", "list", json!({"includeCollections": true})).unwrap();
        assert_eq!(everything.as_array().unwrap().len(), 1);
        let err = call(
            &store,
            "pins",
            "pin",
            json!({"collectionId": "collection_fixture_contacts"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[tokio::test]
    async fn router_envelope_round_trip() {
        let app = router_with_store(Arc::new(Artifacts2Store::new_seeded()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/artifacts/getById")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"json":{"artifactId":"artifact_fixture_photo"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["json"]["name"], "photo.png");
        assert_eq!(body["json"]["contentBase64"], "iVBORw0KGgo=");
    }
}
