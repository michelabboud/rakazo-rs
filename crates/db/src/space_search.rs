//! Search in a space (ACC-11): one query deciding, for five kinds
//! of row, who may see them. Conversations first (bots, then
//! groups that can still be opened), then a shared content budget
//! spent in step order: bot files, group files, routines, bot-chat
//! messages, group-chat messages. Message candidates come from
//! search-token predicates (per key version) or plaintext LIKE,
//! are opened, and are checked in memory.
//! TS source: apps/api/src/content/search.ts. Routine visibility
//! mirrors `routineActorVisibleWhere` (member-threads.ts:159-168);
//! the bins/api `routine_visible_sql!` macro is the same condition
//! with an external-conversation clause the TS search does not
//! have, so it is written out here per the TS text.

use std::collections::HashSet;

use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use rakazo_auth::content_crypto::{DataKey, SearchTokenDomain, query_search_tokens};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::ids::Actor;
use rakazo_contracts::spaces::GROUP_MEMBER_MIN;
use rakazo_contracts::threads_search::{SearchHit, SearchHitKind};
use rakazo_core::search_text::{
    display_name, escape_json_search_wildcards, escape_search_wildcards, extract_links,
    matches_search_query, snippet_around_match,
};

use crate::chat_blocks::{open_blocks, stored_blocks};
use crate::error::DbError;
use crate::tenant::{Tenant, TenantError};

const SEARCH_LIMIT: usize = 25;
const CONVERSATION_HIT_LIMIT: usize = 5;
const UNINDEXED_SCAN_LIMIT: i32 = 200;

/// TS `NOT_DELIVERY`: a delivery is the bot's prompt, hidden in
/// chat, so it is never a result.
const NOT_DELIVERY: &str = r#"NOT (m.blocks @> '[{"kind":"delivery"}]'::jsonb)"#;
/// TS `INDEXED_MESSAGE`.
const INDEXED_MESSAGE: &str = r#"COALESCE(cardinality(m."searchTokens"), 0) > 0"#;
/// TS `UNINDEXED_MESSAGE`.
const UNINDEXED_MESSAGE: &str = r#"COALESCE(cardinality(m."searchTokens"), 0) = 0"#;

/// TS `LISTED_ARTIFACT`: the hidden file types (the MCP app HTML
/// and kept step screenshots).
const LISTED_ARTIFACT: &str = r#"a."mimeType" NOT IN (
    'text/html;profile=mcp-app',
    'image/jpeg;profile=step-screenshot',
    'image/png;profile=step-screenshot',
    'image/webp;profile=step-screenshot',
    'image/gif;profile=step-screenshot')"#;

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("tenant database operation failed")]
    Tenant(#[from] TenantError),
    /// A candidate row could not be opened (the TS error for the
    /// whole search); carries the message id for the log line.
    #[error("stored message blocks could not be opened: {0}")]
    Unreadable(String),
    #[error("space search storage failed: {0}")]
    Storage(#[from] DbError),
}

impl From<sqlx::Error> for SearchError {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error.into())
    }
}

pub type Result<T> = std::result::Result<T, SearchError>;

#[derive(Clone)]
enum Bind {
    Text(String),
    Texts(Vec<String>),
    Ints(Vec<i32>),
    Int(i32),
}

/// Run one dynamic query whose binds are positionally numbered in
/// textual order.
async fn run_query(
    conn: &mut PgConnection,
    sql: String,
    binds: Vec<Bind>,
) -> Result<Vec<sqlx::postgres::PgRow>> {
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in binds {
        query = match bind {
            Bind::Text(value) => query.bind(value),
            Bind::Texts(value) => query.bind(value),
            Bind::Ints(value) => query.bind(value),
            Bind::Int(value) => query.bind(value),
        };
    }
    Ok(query.fetch_all(&mut *conn).await?)
}

fn kind_wire(kind: SearchHitKind) -> &'static str {
    match kind {
        SearchHitKind::Conversation => "conversation",
        SearchHitKind::Message => "message",
        SearchHitKind::File => "file",
        SearchHitKind::Link => "link",
        SearchHitKind::Routine => "routine",
    }
}

/// One bucket of hits with the TS dedupe key (Q16).
struct HitSink {
    conversation: Vec<SearchHit>,
    content: Vec<SearchHit>,
    seen: HashSet<String>,
}

impl HitSink {
    fn new() -> Self {
        Self {
            conversation: Vec::new(),
            content: Vec::new(),
            seen: HashSet::new(),
        }
    }

    fn push(&mut self, bucket_conversation: bool, hit: SearchHit, limit: usize) {
        let key = [
            kind_wire(hit.kind).to_string(),
            hit.bot_id.clone().unwrap_or_default(),
            hit.group_id.clone().unwrap_or_default(),
            hit.message_id.clone().unwrap_or_default(),
            hit.artifact_id.clone().unwrap_or_default(),
            hit.routine_id.clone().unwrap_or_default(),
            hit.url.clone().unwrap_or_default(),
        ]
        .join(":");
        if self.seen.contains(&key) {
            return;
        }
        let bucket = if bucket_conversation {
            &mut self.conversation
        } else {
            &mut self.content
        };
        if bucket.len() >= limit {
            return;
        }
        self.seen.insert(key);
        bucket.push(hit);
    }

    fn into_hits(self) -> Vec<SearchHit> {
        let mut hits = self.conversation;
        hits.extend(self.content);
        hits.truncate(SEARCH_LIMIT);
        hits
    }
}

/// The message-candidate predicate plan (Q11, Q12). Predicates
/// are built against a placeholder base (the scope binds already
/// placed), returning their binds in placeholder order.
struct MessageMatch {
    prefix_sets: Vec<Vec<i32>>,
    pair_sets: Vec<Vec<i32>>,
    /// Neither tokens nor pairs: `(INDEXED OR plaintext)`.
    indexed_or_plain: bool,
    /// No encryption or no keys: the plaintext predicate alone.
    plain_only: bool,
    plaintext_pattern: String,
    limit: i32,
    pages: i32,
}

impl MessageMatch {
    fn token_predicate(base: usize, index: usize) -> String {
        format!(r#"m."searchTokens" @> ${}::int[]"#, base + 1 + index)
    }

    fn main_predicate(&self, base: usize) -> (String, Vec<Bind>) {
        let plaintext = format!(
            "m.blocks::text ILIKE ${}",
            base + self.prefix_sets.len() + 1
        );
        if self.plain_only {
            return (plaintext, vec![Bind::Text(self.plaintext_pattern.clone())]);
        }
        if self.indexed_or_plain {
            return (
                format!("({INDEXED_MESSAGE} OR {plaintext})"),
                vec![Bind::Text(self.plaintext_pattern.clone())],
            );
        }
        let mut binds: Vec<Bind> = self.prefix_sets.iter().cloned().map(Bind::Ints).collect();
        let mut parts: Vec<String> = (0..self.prefix_sets.len())
            .map(|index| Self::token_predicate(base, index))
            .collect();
        parts.push(format!("({UNINDEXED_MESSAGE} AND {plaintext})"));
        binds.push(Bind::Text(self.plaintext_pattern.clone()));
        (format!("({})", parts.join(" OR ")), binds)
    }

    fn pairs_predicate(&self, base: usize) -> Option<(String, Vec<Bind>)> {
        if self.pair_sets.is_empty() {
            return None;
        }
        let parts: Vec<String> = (0..self.pair_sets.len())
            .map(|index| Self::token_predicate(base, index))
            .collect();
        let binds = self.pair_sets.iter().cloned().map(Bind::Ints).collect();
        Some((format!("({})", parts.join(" OR ")), binds))
    }
}

/// TS `messageMatch`: token sets per key version, or plaintext.
fn build_match(keys: &[DataKey], query: &str) -> MessageMatch {
    let pattern = format!("%{}%", escape_json_search_wildcards(query));
    let plain_only = MessageMatch {
        prefix_sets: Vec::new(),
        pair_sets: Vec::new(),
        indexed_or_plain: false,
        plain_only: true,
        plaintext_pattern: pattern,
        limit: SEARCH_LIMIT as i32,
        pages: 1,
    };
    if keys.is_empty() {
        return plain_only;
    }
    let collect = |domain: SearchTokenDomain| -> Vec<Vec<i32>> {
        keys.iter()
            .map(|key| query_search_tokens(key, query, domain))
            .filter(|tokens| !tokens.is_empty())
            .collect()
    };
    let prefix_sets = collect(SearchTokenDomain::Prefix);
    let pair_sets = collect(SearchTokenDomain::HanPair);
    if prefix_sets.is_empty() && pair_sets.is_empty() {
        return MessageMatch {
            prefix_sets,
            pair_sets,
            indexed_or_plain: true,
            plain_only: false,
            plaintext_pattern: plain_only.plaintext_pattern,
            limit: UNINDEXED_SCAN_LIMIT,
            pages: 1,
        };
    }
    MessageMatch {
        prefix_sets,
        pair_sets,
        indexed_or_plain: false,
        plain_only: false,
        plaintext_pattern: plain_only.plaintext_pattern,
        limit: (SEARCH_LIMIT * 4) as i32,
        pages: 5,
    }
}

/// Load (and cache) every space-key row; returns the data keys in
/// version order for token predicates.
async fn load_keys(
    conn: &mut PgConnection,
    ring: &ContentKeyRing,
    space_id: &str,
) -> Result<Vec<DataKey>> {
    let rows = sqlx::query(
        r#"SELECT "id", "version", "masterKeyId", "wrappedKey"
           FROM "space_keys" WHERE "spaceId" = $1 ORDER BY "version" ASC"#,
    )
    .bind(space_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut keys = Vec::new();
    for row in &rows {
        let id: String = row.try_get("id")?;
        let version: i32 = row.try_get("version")?;
        let master: String = row.try_get("masterKeyId")?;
        let wrapped: String = row.try_get("wrappedKey")?;
        let key = ring
            .register_record(&id, space_id, i64::from(version), &master, &wrapped)
            .map_err(|error| SearchError::Storage(DbError::KeyError(error)))?;
        keys.push(key);
    }
    Ok(keys)
}

struct MessageRow {
    id: String,
    seq: i64,
    blocks: Value,
    bot_id: Option<String>,
    bot_name: Option<String>,
    group_id: Option<String>,
    group_name: Option<String>,
}

/// One message scope (Q10): destination columns plus the FROM and
/// WHERE (without the match predicate).
struct MessageScope {
    destination: &'static str,
    from_sql: String,
    binds: Vec<Bind>,
}

impl MessageScope {
    fn bot_scope(space_id: &str, user_id: &str) -> Self {
        Self {
            destination: r#"b.id AS "botId", b.name AS "botName""#,
            from_sql: format!(
                r#"FROM messages m
                   INNER JOIN threads t ON t.id = m."threadId"
                   INNER JOIN bots b ON b.id = COALESCE(t."botId", t."memberBotId") AND b."spaceId" = t."spaceId"
                   WHERE t."spaceId" = $1 AND b."archivedAt" IS NULL AND {NOT_DELIVERY}
                     AND ((t."botId" IS NOT NULL AND b."conversationMode" = 'shared')
                       OR (t."memberUserId" = $2 AND b."conversationMode" = 'private'))"#
            ),
            binds: vec![
                Bind::Text(space_id.to_string()),
                Bind::Text(user_id.to_string()),
            ],
        }
    }

    fn group_scope(space_id: &str, group_ids: &[String]) -> Self {
        Self {
            destination: r#"g.id AS "groupId", g.name AS "groupName""#,
            from_sql: format!(
                r#"FROM messages m
                   INNER JOIN threads t ON t.id = m."threadId"
                   INNER JOIN chat_groups g ON g.id = t."groupId" AND g."spaceId" = t."spaceId"
                   WHERE t."spaceId" = $1 AND g.id = ANY($2::text[]) AND {NOT_DELIVERY}"#
            ),
            binds: vec![
                Bind::Text(space_id.to_string()),
                Bind::Texts(group_ids.to_vec()),
            ],
        }
    }
}

fn collect_binds(scope: &MessageScope, extra: Vec<Bind>) -> Vec<Bind> {
    let mut binds: Vec<Bind> = Vec::new();
    for bind in &scope.binds {
        binds.push(match bind {
            Bind::Text(value) => Bind::Text(value.clone()),
            Bind::Texts(value) => Bind::Texts(value.clone()),
            Bind::Ints(value) => Bind::Ints(value.clone()),
            Bind::Int(value) => Bind::Int(*value),
        });
    }
    binds.extend(extra);
    binds
}

/// Open one candidate page (Q13's rows): sealed blocks decrypt
/// here; a row that cannot be opened fails the whole search.
async fn open_rows(
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    rows: Vec<sqlx::postgres::PgRow>,
) -> Result<Vec<MessageRow>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: String = row.try_get("id")?;
        let thread_id: String = row.try_get("threadId")?;
        let stored: Value = row.try_get("blocks")?;
        let blocks = open_blocks(ring, space_id, &thread_id, &id, &stored)
            .map_err(|_| SearchError::Unreadable(id.clone()))?;
        out.push(MessageRow {
            id,
            seq: i64::from(row.try_get::<i32, _>("seq")?),
            blocks,
            bot_id: row.try_get::<Option<String>, _>("botId").ok().flatten(),
            bot_name: row.try_get::<Option<String>, _>("botName").ok().flatten(),
            group_id: row.try_get::<Option<String>, _>("groupId").ok().flatten(),
            group_name: row.try_get::<Option<String>, _>("groupName").ok().flatten(),
        });
    }
    Ok(out)
}

/// Q13: one opened message contributes its text-block hits, its
/// matching links, or the whole-blocks JSON fallback hit.
fn push_message_hits(row: &MessageRow, query: &str, sink: &mut HitSink, content_budget: usize) {
    let blocks = stored_blocks(&row.blocks);
    let destination_bot = row.bot_id.is_some();
    let title = if destination_bot {
        row.bot_name.clone().unwrap_or_default()
    } else {
        row.group_name.clone().unwrap_or_default()
    };
    let mut message_hit = false;
    for block in &blocks {
        if block.get("kind").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let Some(text) = block.get("text").and_then(Value::as_str) else {
            continue;
        };
        if matches_search_query(query, text) {
            let mut hit = SearchHit {
                kind: SearchHitKind::Message,
                title: title.clone(),
                snippet: snippet_around_match(text, query),
                message_id: Some(row.id.clone()),
                seq: Some(row.seq),
                ..base_hit()
            };
            attach_destination(&mut hit, row);
            sink.push(false, hit, content_budget);
            message_hit = true;
        }
        for url in extract_links(text) {
            if matches_search_query(query, &url) {
                let mut hit = SearchHit {
                    kind: SearchHitKind::Link,
                    title: url.clone(),
                    snippet: snippet_around_match(text, query),
                    message_id: Some(row.id.clone()),
                    seq: Some(row.seq),
                    url: Some(url),
                    ..base_hit()
                };
                attach_destination(&mut hit, row);
                sink.push(false, hit, content_budget);
            }
        }
    }
    if !message_hit {
        let rendered = serde_json::to_string(&Value::Array(blocks)).unwrap_or_default();
        if matches_search_query(query, &rendered) {
            let mut hit = SearchHit {
                kind: SearchHitKind::Message,
                title: title.clone(),
                snippet: query.to_string(),
                message_id: Some(row.id.clone()),
                seq: Some(row.seq),
                ..base_hit()
            };
            attach_destination(&mut hit, row);
            sink.push(false, hit, content_budget);
        }
    }
}

fn base_hit() -> SearchHit {
    SearchHit {
        kind: SearchHitKind::Conversation,
        bot_id: None,
        bot_name: None,
        group_id: None,
        group_name: None,
        title: String::new(),
        snippet: String::new(),
        message_id: None,
        seq: None,
        artifact_id: None,
        routine_id: None,
        url: None,
    }
}

fn attach_destination(hit: &mut SearchHit, row: &MessageRow) {
    // Discriminate on groupId (not name): empty group names must
    // still target the group (Q13).
    if row.group_id.is_some() {
        hit.group_id = row.group_id.clone();
        hit.group_name = Some(row.group_name.clone().unwrap_or_default());
    } else {
        hit.bot_id = row.bot_id.clone();
        hit.bot_name = row.bot_name.clone();
    }
}

/// TS `findArtifactMessages`: the newest message in the shown chat
/// naming each artifact id.
async fn find_artifact_messages(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    artifacts: &[(String, String)],
    group_target: bool,
) -> Result<std::collections::HashMap<String, (String, i64)>> {
    let mut found = std::collections::HashMap::new();
    if artifacts.is_empty() {
        return Ok(found);
    }
    let (target_column, shown_chat) = if group_target {
        ("t.\"groupId\"", "t.\"memberUserId\" IS NULL")
    } else {
        (
            "COALESCE(t.\"botId\", t.\"memberBotId\")",
            "EXISTS (SELECT 1 FROM bots b WHERE b.id = cand.\"targetId\" \
             AND ((t.\"botId\" IS NOT NULL AND b.\"conversationMode\" = 'shared') \
               OR (t.\"memberUserId\" = $4 AND b.\"conversationMode\" = 'private')))",
        )
    };
    let artifact_ids: Vec<String> = artifacts.iter().map(|(id, _)| id.clone()).collect();
    let target_ids: Vec<String> = artifacts.iter().map(|(_, target)| target.clone()).collect();
    let sql = format!(
        r#"SELECT cand."artifactId" AS "artifactId", m.id AS "id", m.seq AS "seq"
           FROM unnest($1::text[], $2::text[]) AS cand("artifactId", "targetId")
           CROSS JOIN LATERAL (
             SELECT m.id, m.seq
             FROM messages m
             INNER JOIN threads t ON t.id = m."threadId"
             WHERE t."spaceId" = $3 AND {target_column} = cand."targetId" AND {shown_chat}
               AND m.blocks::text ILIKE ('%' || cand."artifactId" || '%')
             ORDER BY m."createdAt" DESC, m.id DESC
             LIMIT 1
           ) m"#
    );
    let mut stmt = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&artifact_ids)
        .bind(&target_ids)
        .bind(space_id);
    if !group_target {
        stmt = stmt.bind(user_id);
    }
    let rows = stmt.fetch_all(&mut *conn).await?;
    for row in &rows {
        let artifact_id: String = row.try_get("artifactId")?;
        let id: String = row.try_get("id")?;
        let seq: i32 = row.try_get("seq")?;
        found.insert(artifact_id, (id, i64::from(seq)));
    }
    Ok(found)
}

/// One scope's message paging (Q12): plain OFFSET pages, or the
/// pair-predicate union window. Returns true when the content
/// budget filled.
#[allow(clippy::too_many_arguments)]
async fn search_scope_messages(
    conn: &mut PgConnection,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    scope: &MessageScope,
    m: &MessageMatch,
    query: &str,
    sink: &mut HitSink,
    content_budget: usize,
) -> Result<bool> {
    let base = scope.binds.len();
    let process = |rows: Vec<MessageRow>, sink: &mut HitSink| {
        for row in &rows {
            push_message_hits(row, query, sink, content_budget);
        }
    };
    if m.pair_sets.is_empty() {
        let (predicate, pred_binds) = m.main_predicate(base);
        let limit_at = base + pred_binds.len() + 1;
        for page in 0..m.pages {
            let sql = format!(
                r#"SELECT m.id, m."threadId", m.seq, m.blocks, {} {} AND {predicate}
                   ORDER BY m."createdAt" DESC, m.id DESC LIMIT ${limit_at} OFFSET ${}"#,
                scope.destination,
                scope.from_sql,
                limit_at + 1
            );
            let mut binds = collect_binds(scope, pred_binds.clone());
            binds.push(Bind::Int(m.limit));
            binds.push(Bind::Int(page * m.limit));
            let rows = run_query(conn, sql, binds).await?;
            let page_len = rows.len();
            let opened = open_rows(ring, space_id, rows).await?;
            process(opened, sink);
            if sink.content.len() >= content_budget {
                return Ok(true);
            }
            if (page_len as i32) < m.limit {
                break;
            }
        }
        return Ok(false);
    }

    // Pair tokens: limit both predicates independently (budget =
    // limit × pages), union the ids, then page by position.
    let budget = m.limit * m.pages;
    let (main_sql, main_binds) = m.main_predicate(base);
    let main_limit_at = base + main_binds.len() + 1;
    let pairs_base = main_limit_at;
    let (pairs_sql, pairs_binds) = m.pairs_predicate(pairs_base).expect("pair sets present");
    let pairs_limit_at = pairs_base + pairs_binds.len() + 1;
    let order = r#"ORDER BY m."createdAt" DESC, m.id DESC"#;
    let sql = format!(
        r#"SELECT id FROM (
             (SELECT m.id, m."createdAt" {from} AND {main_sql} {order} LIMIT ${main_limit_at})
             UNION
             (SELECT m.id, m."createdAt" {from} AND {pairs_sql} {order} LIMIT ${pairs_limit_at})
           ) candidates
           ORDER BY "createdAt" DESC, id DESC"#,
        from = scope.from_sql,
    );
    let mut binds = collect_binds(scope, main_binds);
    binds.push(Bind::Int(budget));
    binds.extend(pairs_binds);
    binds.push(Bind::Int(budget));
    let id_rows = run_query(conn, sql, binds).await?;
    let mut ids: Vec<String> = Vec::with_capacity(id_rows.len());
    for row in &id_rows {
        ids.push(row.try_get::<String, _>("id")?);
    }
    for chunk in ids.chunks(SEARCH_LIMIT * 4) {
        let at = base + 1;
        let sql = format!(
            r#"SELECT m.id, m."threadId", m.seq, m.blocks, {} {} AND m.id = ANY(${at}::text[])
               ORDER BY array_position(${at}::text[], m.id)"#,
            scope.destination, scope.from_sql
        );
        let mut binds = collect_binds(scope, Vec::new());
        binds.push(Bind::Texts(chunk.to_vec()));
        let rows = run_query(conn, sql, binds).await?;
        let opened = open_rows(ring, space_id, rows).await?;
        process(opened, sink);
        if sink.content.len() >= content_budget {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Q1-Q17: the whole space search in one read-only snapshot.
pub async fn query(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    actor: &Actor,
    query: &str,
) -> Result<Vec<SearchHit>> {
    let query = query.trim();
    // Postgres stores no NUL byte in text or jsonb, so a query
    // containing one matches nothing (Q1).
    if query.is_empty() || query.contains('\0') {
        return Ok(Vec::new());
    }
    let space_id = actor.space_id.as_str();
    let user_id = actor.user_id.as_str();
    let (mut tx, _membership) = Tenant { space_id, user_id }.read(pool).await?;
    let conn: &mut PgConnection = &mut tx;

    let keys = match ring {
        Some(ring) => load_keys(conn, ring, space_id).await?,
        None => Vec::new(),
    };
    let m = build_match(&keys, query);
    let like_pattern = format!("%{}%", escape_search_wildcards(query));
    let mut sink = HitSink::new();

    // Q3: bot conversations.
    let bot_rows = run_query(
        conn,
        format!(
            r#"SELECT id, name, description, "conversationMode" FROM bots
               WHERE "spaceId" = $1 AND "archivedAt" IS NULL
                 AND (name ILIKE $2 OR description ILIKE $2)
               ORDER BY "createdAt" ASC, id ASC LIMIT {CONVERSATION_HIT_LIMIT}"#
        ),
        vec![
            Bind::Text(space_id.to_string()),
            Bind::Text(like_pattern.clone()),
        ],
    )
    .await?;
    for row in &bot_rows {
        let name: String = row.try_get("name")?;
        let description: String = row.try_get("description")?;
        let snippet = if description.is_empty() {
            display_name(&name, "")
        } else {
            description
        };
        sink.push(
            true,
            SearchHit {
                kind: SearchHitKind::Conversation,
                bot_id: Some(row.try_get::<String, _>("id")?),
                bot_name: Some(name.clone()),
                title: name.clone(),
                snippet,
                ..base_hit()
            },
            CONVERSATION_HIT_LIMIT * 2,
        );
    }

    // Q4: groups that can still be opened.
    let group_id_rows = run_query(
        conn,
        format!(
            r#"SELECT g.id FROM chat_groups g
               WHERE g."spaceId" = $1 AND g."archivedAt" IS NULL
                 AND (SELECT COUNT(*) FROM chat_group_members gm
                      INNER JOIN bots gb ON gb.id = gm."botId"
                      WHERE gm."groupId" = g.id AND gb."archivedAt" IS NULL) >= {GROUP_MEMBER_MIN}"#
        ),
        vec![Bind::Text(space_id.to_string())],
    )
    .await?;
    let openable_group_ids: Vec<String> = group_id_rows
        .iter()
        .map(|row| row.try_get::<String, _>("id"))
        .collect::<std::result::Result<_, _>>()?;
    if !openable_group_ids.is_empty() {
        let group_rows = run_query(
            conn,
            format!(
                r#"SELECT id, name FROM chat_groups
                   WHERE "spaceId" = $1 AND id = ANY($2::text[]) AND name ILIKE $3
                   ORDER BY "createdAt" ASC, id ASC LIMIT {CONVERSATION_HIT_LIMIT}"#
            ),
            vec![
                Bind::Text(space_id.to_string()),
                Bind::Texts(openable_group_ids.clone()),
                Bind::Text(like_pattern.clone()),
            ],
        )
        .await?;
        for row in &group_rows {
            let name: String = row.try_get("name")?;
            sink.push(
                true,
                SearchHit {
                    kind: SearchHitKind::Conversation,
                    group_id: Some(row.try_get::<String, _>("id")?),
                    group_name: Some(name.clone()),
                    title: name.clone(),
                    snippet: display_name(&name, ""),
                    ..base_hit()
                },
                CONVERSATION_HIT_LIMIT * 2,
            );
        }
    }

    // Q5: the shared content budget.
    let content_budget = SEARCH_LIMIT.saturating_sub(sink.conversation.len());

    // Q7: files of bots.
    let bot_files = run_query(
        conn,
        format!(
            r#"SELECT a.id, a."botId", a.name, a."mimeType", a.size, b.name AS "botName"
               FROM artifacts a
               INNER JOIN bots b ON b.id = a."botId"
               WHERE a."spaceId" = $1 AND a."groupId" IS NULL AND a."botId" IS NOT NULL
                 AND a.name ILIKE $2 AND b."archivedAt" IS NULL
                 AND (a."memberUserId" IS NULL OR a."memberUserId" = $3)
                 AND {LISTED_ARTIFACT}
               ORDER BY a."createdAt" ASC, a.id ASC LIMIT {SEARCH_LIMIT}"#
        ),
        vec![
            Bind::Text(space_id.to_string()),
            Bind::Text(like_pattern.clone()),
            Bind::Text(user_id.to_string()),
        ],
    )
    .await?;
    let mut bot_targets: Vec<(String, String)> = Vec::new();
    for row in &bot_files {
        bot_targets.push((
            row.try_get::<String, _>("id")?,
            row.try_get::<String, _>("botId")?,
        ));
    }
    let bot_messages = find_artifact_messages(conn, space_id, user_id, &bot_targets, false).await?;
    for row in &bot_files {
        let artifact_id: String = row.try_get("id")?;
        let Some((message_id, seq)) = bot_messages.get(&artifact_id) else {
            continue;
        };
        sink.push(
            false,
            SearchHit {
                kind: SearchHitKind::File,
                bot_id: Some(row.try_get::<String, _>("botId")?),
                bot_name: Some(row.try_get::<String, _>("botName")?),
                title: row.try_get::<String, _>("name")?,
                snippet: format!(
                    "{}, {} bytes",
                    row.try_get::<String, _>("mimeType")?,
                    row.try_get::<i32, _>("size")?
                ),
                message_id: Some(message_id.clone()),
                seq: Some(*seq),
                artifact_id: Some(artifact_id),
                ..base_hit()
            },
            content_budget,
        );
    }
    if sink.content.len() >= content_budget {
        return Ok(sink.into_hits());
    }

    // Q8: files of groups.
    let group_files = run_query(
        conn,
        format!(
            r#"SELECT a.id, a."groupId", a.name, a."mimeType", a.size, g.name AS "groupName"
               FROM artifacts a
               INNER JOIN chat_groups g ON g.id = a."groupId"
               WHERE a."spaceId" = $1 AND a."groupId" = ANY($2::text[])
                 AND a.name ILIKE $3 AND {LISTED_ARTIFACT}
               ORDER BY a."createdAt" ASC, a.id ASC LIMIT {SEARCH_LIMIT}"#
        ),
        vec![
            Bind::Text(space_id.to_string()),
            Bind::Texts(openable_group_ids.clone()),
            Bind::Text(like_pattern.clone()),
        ],
    )
    .await?;
    let mut group_targets: Vec<(String, String)> = Vec::new();
    for row in &group_files {
        group_targets.push((
            row.try_get::<String, _>("id")?,
            row.try_get::<String, _>("groupId")?,
        ));
    }
    let group_messages =
        find_artifact_messages(conn, space_id, user_id, &group_targets, true).await?;
    for row in &group_files {
        let artifact_id: String = row.try_get("id")?;
        let Some((message_id, seq)) = group_messages.get(&artifact_id) else {
            continue;
        };
        sink.push(
            false,
            SearchHit {
                kind: SearchHitKind::File,
                group_id: Some(row.try_get::<String, _>("groupId")?),
                group_name: Some(row.try_get::<String, _>("groupName")?),
                title: row.try_get::<String, _>("name")?,
                snippet: format!(
                    "{}, {} bytes",
                    row.try_get::<String, _>("mimeType")?,
                    row.try_get::<i32, _>("size")?
                ),
                message_id: Some(message_id.clone()),
                seq: Some(*seq),
                artifact_id: Some(artifact_id),
                ..base_hit()
            },
            content_budget,
        );
    }
    if sink.content.len() >= content_budget {
        return Ok(sink.into_hits());
    }

    // Q9: routines (see the module note on routine visibility).
    let routine_rows = run_query(
        conn,
        format!(
            r#"SELECT r.id, r."botId", r.name, r.prompt, b.name AS "botName"
               FROM routines r
               INNER JOIN bots b ON b.id = r."botId"
               WHERE r."spaceId" = $1 AND b."archivedAt" IS NULL
                 AND (r.name ILIKE $2 OR r.prompt ILIKE $2)
                 AND (r."memberUserId" = $3
                   OR (r."memberUserId" IS NULL AND b."conversationMode" = 'shared')
                   OR (r."memberUserId" IS NULL AND r."userId" = $3)
                   OR (r."memberUserId" IS NULL AND EXISTS (
                        SELECT 1 FROM threads rt
                        WHERE rt.id = r."threadId" AND rt."groupId" IS NOT NULL)))
               ORDER BY r."createdAt" ASC, r.id ASC LIMIT {SEARCH_LIMIT}"#
        ),
        vec![
            Bind::Text(space_id.to_string()),
            Bind::Text(like_pattern.clone()),
            Bind::Text(user_id.to_string()),
        ],
    )
    .await?;
    for row in &routine_rows {
        let prompt: String = row.try_get("prompt")?;
        sink.push(
            false,
            SearchHit {
                kind: SearchHitKind::Routine,
                bot_id: Some(row.try_get::<String, _>("botId")?),
                bot_name: Some(row.try_get::<String, _>("botName")?),
                title: row.try_get::<String, _>("name")?,
                snippet: snippet_around_match(&prompt, query),
                routine_id: Some(row.try_get::<String, _>("id")?),
                ..base_hit()
            },
            content_budget,
        );
    }
    if sink.content.len() >= content_budget {
        return Ok(sink.into_hits());
    }

    // Q10-Q13: messages of bot chats, then group chats.
    let bot_scope = MessageScope::bot_scope(space_id, user_id);
    if search_scope_messages(
        conn,
        ring,
        space_id,
        &bot_scope,
        &m,
        query,
        &mut sink,
        content_budget,
    )
    .await?
    {
        return Ok(sink.into_hits());
    }
    let group_scope = MessageScope::group_scope(space_id, &openable_group_ids);
    search_scope_messages(
        conn,
        ring,
        space_id,
        &group_scope,
        &m,
        query,
        &mut sink,
        content_budget,
    )
    .await?;
    Ok(sink.into_hits())
}
