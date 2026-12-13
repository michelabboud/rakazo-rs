//! PostgreSQL handlers for member and shared scratchpads.

use rakazo_contracts::{
    bots_memory::{
        CreateScratchpadItemInput, SCRATCHPAD_ITEM_TITLE_MAX_LENGTH, ScratchpadItem,
        ScratchpadItemStatus,
    },
    bots_rpc::{ScratchpadListInput, ScratchpadRemoveInput, ScratchpadUpdateInput},
    ids::{Actor, ConversationMode, Id},
    threads::CHAT_MOVED_ERROR_CODE,
};
use rakazo_db::{
    pg_timestamp::iso_millis,
    scratchpad::{
        NewScratchpadItem, ScratchpadError, ScratchpadPatch, ScratchpadRecord, ScratchpadRepository,
    },
};
use serde_json::{Value, json};

use crate::{
    rpc::{RpcError, isolation_not_found},
    rpc_pg,
    store::BOT_SETTINGS_FORBIDDEN,
};

const MAX_NOTES_LENGTH: usize = 4000;

pub(crate) async fn dispatch(
    repo: &ScratchpadRepository,
    actor: &Actor,
    method: &str,
    input: &Value,
) -> Result<Value, RpcError> {
    let tenant = rpc_pg::tenant(actor);
    match method {
        "list" => {
            let input: ScratchpadListInput = rpc_pg::input(input, &["status", "includeDone"])?;
            check_id(&input.bot_id)?;
            let rows = repo
                .list(
                    tenant,
                    &input.bot_id,
                    input.status.map(status_name),
                    input.include_done.unwrap_or(false),
                )
                .await
                .map_err(|error| map_error("scratchpad.list", error))?;
            rpc_pg::output(rows.into_iter().map(item_dto).collect::<Vec<_>>())
        }
        "create" => {
            let input: CreateScratchpadItemInput = rpc_pg::input(input, &["conversationMode"])?;
            check_id(&input.bot_id)?;
            let item = repo
                .create(
                    tenant,
                    NewScratchpadItem {
                        bot_id: &input.bot_id,
                        title: title(&input.title)?,
                        notes: notes(&input.notes)?,
                        status: status_name(input.status),
                        draft_private: input
                            .conversation_mode
                            .map(|mode| mode == ConversationMode::Private),
                    },
                )
                .await
                .map_err(|error| map_error("scratchpad.create", error))?;
            rpc_pg::output(item_dto(item))
        }
        "update" => {
            let input: ScratchpadUpdateInput = rpc_pg::input(input, &["title", "status", "notes"])?;
            check_id(&input.item_id)?;
            let patch = ScratchpadPatch {
                title: input.title.as_deref().map(title).transpose()?,
                status: input.status.map(status_name),
                notes: input.notes.as_deref().map(notes).transpose()?,
            };
            let item = repo
                .update(tenant, &input.item_id, patch)
                .await
                .map_err(|error| map_error("scratchpad.update", error))?;
            rpc_pg::output(item_dto(item))
        }
        "remove" => {
            let input: ScratchpadRemoveInput = rpc_pg::input(input, &[])?;
            check_id(&input.item_id)?;
            repo.remove(tenant, &input.item_id)
                .await
                .map_err(|error| map_error("scratchpad.remove", error))?;
            Ok(json!({ "ok": true }))
        }
        _ => Err(RpcError::not_found("scratchpad")),
    }
}

fn check_id(id: &str) -> Result<(), RpcError> {
    Id::try_from(id)
        .map(|_| ())
        .map_err(|_| RpcError::validation_failed())
}

fn title(value: &str) -> Result<&str, RpcError> {
    let trimmed = rpc_pg::trim(value);
    if trimmed.is_empty()
        || trimmed.encode_utf16().count() > SCRATCHPAD_ITEM_TITLE_MAX_LENGTH
        || trimmed.contains('\0')
    {
        return Err(RpcError::validation_failed());
    }
    Ok(trimmed)
}

fn notes(value: &str) -> Result<&str, RpcError> {
    if value.encode_utf16().count() > MAX_NOTES_LENGTH || value.contains('\0') {
        return Err(RpcError::validation_failed());
    }
    Ok(rpc_pg::trim(value))
}

fn status_name(status: ScratchpadItemStatus) -> &'static str {
    match status {
        ScratchpadItemStatus::Open => "open",
        ScratchpadItemStatus::Parked => "parked",
        ScratchpadItemStatus::Done => "done",
    }
}

fn item_dto(row: ScratchpadRecord) -> ScratchpadItem {
    ScratchpadItem {
        id: row.id,
        bot_id: row.bot_id,
        title: row.title,
        status: match row.status.as_str() {
            "parked" => ScratchpadItemStatus::Parked,
            "done" => ScratchpadItemStatus::Done,
            // Old rows with unknown status still render, as in mapScratchpadItem.
            _ => ScratchpadItemStatus::Open,
        },
        notes: row.notes,
        created_at: iso_millis(row.created_at),
        updated_at: iso_millis(row.updated_at),
    }
}

fn map_error(procedure: &str, error: ScratchpadError) -> RpcError {
    match error {
        ScratchpadError::Tenant(error) => rpc_pg::tenant_error(procedure, error),
        ScratchpadError::Database(error) => rpc_pg::storage_error(procedure, error),
        ScratchpadError::Missing => isolation_not_found(),
        ScratchpadError::Locked => RpcError::forbidden(BOT_SETTINGS_FORBIDDEN),
        ScratchpadError::ChatMoved => RpcError {
            code: CHAT_MOVED_ERROR_CODE,
            message: "This chat changed. Open it again to send.".into(),
            status: 409,
        },
    }
}
