//! `pages.list` and `pages.get` over Postgres (PAG-1).
//! TS `listPages` and `getPage` in
//! `apps/api/src/content/pages.ts`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use chrono::NaiveDateTime;
use rakazo_contracts::artifacts::{
    PAGE_LIST_MAX_LIMIT, PageAbility, PageDetail as PageDetailDto, PageGetInput, PageImages,
    PageOwner, PagesListInput, PagesListOutput,
};
use rakazo_contracts::ids::Actor;
use rakazo_db::pages::{ListCursor, list_pages, page_detail, page_secret_ciphertext};
use serde_json::{Value, json};

use super::{PagesPgState, iso_text, parse, run_pg, storage_error, summary_dto, to_value, uri_component};
use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_pages2::{b64url_decode, b64url_encode};

const DEFAULT_LIST_LIMIT: i64 = 30;
const MAX_LIST_QUERY_LENGTH: usize = 200;

/// TS `encodeCursor`: the last row as base64url JSON.
fn encode_cursor(row: &rakazo_db::pages::PageSummary) -> String {
    let raw = json!({
        "pinnedAt": row.pinned_at.map(iso_text),
        "updatedAt": iso_text(row.updated_at),
        "id": row.id,
    })
    .to_string();
    b64url_encode(raw.as_bytes())
}

/// TS `decodeCursor`: the id carries no NUL and both stamps
/// parse as dates, or the cursor is invalid.
fn decode_cursor(value: &str) -> Result<ListCursor, RpcError> {
    let bad = || RpcError::bad_request("Invalid page list cursor");
    let bytes = b64url_decode(value).ok_or_else(bad)?;
    let text = String::from_utf8(bytes).map_err(|_| bad())?;
    let parsed: Value = serde_json::from_str(&text).map_err(|_| bad())?;
    let id = parsed.get("id").and_then(Value::as_str).ok_or_else(bad)?;
    let updated_at = parsed
        .get("updatedAt")
        .and_then(Value::as_str)
        .ok_or_else(bad)?;
    let pinned_at = match parsed.get("pinnedAt") {
        Some(Value::Null) | None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(bad()),
    };
    let stamp = |s: &str| -> Result<NaiveDateTime, RpcError> {
        chrono::DateTime::parse_from_rfc3339(s)
            .map(|dt| dt.naive_utc())
            .map_err(|_| bad())
    };
    if id.contains('\0') {
        return Err(bad());
    }
    Ok(ListCursor {
        pinned_at: pinned_at.as_deref().map(stamp).transpose()?,
        updated_at: stamp(updated_at)?,
        id: id.to_owned(),
    })
}

/// `POST /rpc/pages/list` (TS `pages.list`).
pub(crate) async fn list_h(
    State(state): State<PagesPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&state, &actor, &body, |state, actor, input| async move {
        list(&state, &actor, &input).await
    })
    .await
}

async fn list(state: &PagesPgState, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
    let parsed: PagesListInput = parse(input, "pages.list")?;
    let limit = parsed.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    if !(1..=PAGE_LIST_MAX_LIMIT as i64).contains(&limit) {
        return Err(RpcError::bad_request("Invalid page list limit"));
    }
    let cursor = parsed.cursor.as_deref().map(decode_cursor).transpose()?;
    let query = parsed
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty());
    if let Some(q) = query
        && q.chars().count() > MAX_LIST_QUERY_LENGTH
    {
        return Err(RpcError::bad_request("Invalid page list query"));
    }
    // Postgres stores no NUL byte in text, so a title filter
    // containing one matches no page; the db reads nothing.
    let rows = list_pages(
        &state.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        parsed.bot_id.as_ref().map(|id| id.as_str()),
        parsed.group_id.as_ref().map(|id| id.as_str()),
        query,
        cursor.as_ref(),
        limit + 1,
    )
    .await
    .map_err(|_| storage_error())?;
    let has_more = rows.len() as i64 > limit;
    let kept: Vec<&rakazo_db::pages::PageSummary> = rows.iter().take(limit as usize).collect();
    let next_cursor = if has_more {
        kept.last().map(|row| encode_cursor(row))
    } else {
        None
    };
    let items = kept
        .iter()
        .map(|row| summary_dto(row))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(to_value(PagesListOutput {
        items,
        next_cursor,
    }))
}

/// The stored images column as the wire map (TS
/// `pageVersionImages`): an object of name to id, or an
/// empty map when the stored value does not parse as one.
fn wire_images(stored: &Value) -> PageImages {
    let mut out = PageImages::new();
    let Value::Object(map) = stored else {
        return out;
    };
    for (name, value) in map {
        let Some(raw) = value.as_str() else {
            return PageImages::new();
        };
        let Ok(id) = rakazo_contracts::ids::Id::new(raw.to_owned()) else {
            return PageImages::new();
        };
        out.insert(name.clone(), id);
    }
    out
}

/// The abilities this release knows, in contract order,
/// that the stored version carries (TS
/// `knownPageAbilities`).
fn wire_abilities(stored: &[String]) -> Vec<PageAbility> {
    [PageAbility::Ask, PageAbility::Notify]
        .into_iter()
        .filter(|ability| {
            let word = match ability {
                PageAbility::Ask => "ask",
                PageAbility::Notify => "notify",
            };
            stored.iter().any(|value| value == word)
        })
        .collect()
}

/// `<web origin>/p/<title slug>-<token>` (TS
/// `pageShareUrl`; the NFKD fold is the ASCII seam the
/// memory router already carries).
fn share_url(web_origin: &str, title: &str, token: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = true;
    for ch in title.chars().take(60) {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        format!("{web_origin}/p/{token}")
    } else {
        format!("{web_origin}/p/{slug}-{token}")
    }
}

/// The card's link URL (TS `shareUrlFor`): people pages
/// point at the review path, link pages open their sealed
/// token, and any unreadable token hides the link.
async fn share_url_for(state: &PagesPgState, detail: &rakazo_db::pages::PageDetail) -> Option<String> {
    let summary = &detail.summary;
    if summary.visibility == "people" {
        return Some(format!(
            "{}/review/{}",
            state.web_origin,
            uri_component(&summary.id)
        ));
    }
    if summary.visibility != "link" {
        return None;
    }
    let secret_id = summary.share_secret_id.as_ref()?;
    let key = state.auth_secret.as_ref()?;
    let ciphertext = page_secret_ciphertext(&state.pool, secret_id)
        .await
        .ok()
        .flatten()?;
    let token = rakazo_auth::secret_seal::open_secret(key, secret_id, &ciphertext).ok()?;
    Some(share_url(&state.web_origin, &summary.title, &token))
}

/// `POST /rpc/pages/get` (TS `pages.get`).
pub(crate) async fn get_h(
    State(state): State<PagesPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&state, &actor, &body, |state, actor, input| async move {
        get(&state, &actor, &input).await
    })
    .await
}

async fn get(state: &PagesPgState, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
    let parsed: PageGetInput = parse(input, "pages.get")?;
    if parsed.version.is_some_and(|v| v <= 0) {
        return Err(RpcError::bad_request("pages.get version must be positive"));
    }
    let version = parsed.version.and_then(|v| i32::try_from(v).ok());
    if parsed.version.is_some() && version.is_none() {
        return Err(super::isolation_not_found());
    }
    let link = parsed.link.unwrap_or(false);
    let dto = detail_dto(state, actor, parsed.page_id.as_str(), version, link).await?;
    Ok(to_value(dto))
}

/// The get answer for one owned page (TS `getPage`): the
/// app view route reads the same shape for its owner.
pub(crate) async fn detail_dto(
    state: &PagesPgState,
    actor: &Actor,
    page_id: &str,
    version: Option<i32>,
    link: bool,
) -> Result<PageDetailDto, RpcError> {
    let detail = page_detail(
        &state.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        page_id,
        version,
    )
    .await
    .map_err(|_| storage_error())?
    .ok_or_else(super::isolation_not_found)?;
    let stored = detail.stored.as_ref().ok_or_else(super::isolation_not_found)?;
    let (share_url, print_url, app_url) = if link {
        let space = uri_component(actor.space_id.as_str());
        let page = uri_component(detail.summary.id.as_str());
        (
            share_url_for(state, &detail).await,
            Some(format!("{}/page/{page}/print?space={space}", state.web_origin)),
            Some(format!("{}/page/{page}?space={space}", state.web_origin)),
        )
    } else {
        (None, None, None)
    };
    Ok(PageDetailDto {
        summary: summary_dto(&detail.summary)?,
        version: i64::from(detail.version),
        code: stored.code.clone(),
        images: wire_images(&stored.images),
        abilities: wire_abilities(&stored.abilities),
        owner: PageOwner {
            name: detail.owner_name.clone(),
            image: detail.owner_image.clone(),
        },
        share_url,
        print_url,
        app_url,
        reader_state: None,
    })
}
