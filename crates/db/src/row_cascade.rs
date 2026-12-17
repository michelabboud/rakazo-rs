//! The rows no foreign key removes (ORG-10 step 1):
//! the worker's rows of a thread, bot or space
//! (`rakazo_runs`, the `run:<id>` jobs), the share
//! secrets of pages, and the stored-file names of what
//! a delete takes with it. ORG-7, 21, 22 and account
//! deletion reuse these. No statement here touches a
//! table a foreign key empties.

use sqlx::{PgConnection, QueryBuilder, Row};

/// One page-share secret row, read before its page (and
/// the row itself) goes away: the caller forgets the
/// ciphertext in the remote secret store after commit.
#[derive(Clone, Debug)]
pub struct PageShareSecret {
    pub id: String,
    pub ciphertext: String,
}

/// What ending page links leaves behind (R2): the image
/// storage keys to delete from object storage and the
/// share secrets whose rows were deleted.
#[derive(Clone, Debug, Default)]
pub struct PageRemains {
    pub image_keys: Vec<String>,
    pub share_secrets: Vec<PageShareSecret>,
}

/// Which pages a link-ending applies to.
#[derive(Clone, Copy)]
pub enum PageFilter<'a> {
    Group(&'a str),
    Groups(&'a [String]),
    Space(&'a str),
}

impl PageFilter<'_> {
    fn push_on(&self, builder: &mut QueryBuilder<sqlx::Postgres>, alias: &str) {
        match self {
            PageFilter::Group(group_id) => {
                builder.push(format!(r#"{alias}."groupId" = "#));
                builder.push_bind(group_id.to_owned());
            }
            PageFilter::Groups(group_ids) => {
                builder.push(format!(r#"{alias}."groupId" = ANY("#));
                builder.push_bind(group_ids.to_vec());
                builder.push(")");
            }
            PageFilter::Space(space_id) => {
                builder.push(format!(r#"{alias}."spaceId" = "#));
                builder.push_bind(space_id.to_owned());
            }
        }
    }
}

/// End the share links of the matching pages (R2): the
/// pages go private with no token hash (locking their
/// rows, so a link made meanwhile is read below), their
/// secret rows are deleted, and the page-image storage
/// keys are collected. TS `deletePageShareSecrets` plus
/// `pageImageStorageKeys` in one pass.
pub async fn end_page_links(
    tx: &mut PgConnection,
    filter: PageFilter<'_>,
) -> Result<PageRemains, sqlx::Error> {
    let mut update = QueryBuilder::new(r#"UPDATE pages p SET visibility = 'private', "shareTokenHash" = NULL WHERE "#);
    filter.push_on(&mut update, "p");
    update.build().execute(&mut *tx).await?;

    let mut read = QueryBuilder::new(
        r#"SELECT s.id, s.ciphertext FROM secrets s
           JOIN pages p ON p."shareSecretId" = s.id WHERE "#,
    );
    filter.push_on(&mut read, "p");
    let rows = read.build().fetch_all(&mut *tx).await?;
    let share_secrets: Vec<PageShareSecret> = rows
        .iter()
        .map(|row| PageShareSecret {
            id: row.try_get("id").unwrap_or_default(),
            ciphertext: row.try_get("ciphertext").unwrap_or_default(),
        })
        .collect();
    if !share_secrets.is_empty() {
        let ids: Vec<String> = share_secrets.iter().map(|s| s.id.clone()).collect();
        sqlx::query(r#"DELETE FROM secrets WHERE id = ANY($1)"#)
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
    }

    let mut images = QueryBuilder::new(
        r#"SELECT pi."storageKey" FROM page_images pi
           JOIN pages p ON p.id = pi."pageId" WHERE "#,
    );
    filter.push_on(&mut images, "p");
    let rows = images.build().fetch_all(&mut *tx).await?;
    let image_keys: Vec<String> = rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>("storageKey").ok())
        .collect();

    Ok(PageRemains {
        image_keys,
        share_secrets,
    })
}

/// What deleting groups leaves behind (R3).
#[derive(Clone, Debug, Default)]
pub struct GroupRemains {
    pub artifact_keys: Vec<String>,
    pub pages: PageRemains,
}

/// Read the artifact storage keys of the groups, end their
/// pages' share links (R2), then delete the group rows;
/// the database removes members, threads, artifacts and
/// pages. TS `removeGroup`'s reads plus its delete.
pub async fn delete_groups(
    tx: &mut PgConnection,
    group_ids: &[String],
) -> Result<GroupRemains, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT "storageKey" FROM artifacts WHERE "groupId" = ANY($1) ORDER BY id"#,
    )
    .bind(group_ids)
    .fetch_all(&mut *tx)
    .await?;
    let artifact_keys: Vec<String> = rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>("storageKey").ok())
        .collect();
    let pages = end_page_links(tx, PageFilter::Groups(group_ids)).await?;
    sqlx::query(r#"DELETE FROM chat_groups WHERE id = ANY($1)"#)
        .bind(group_ids)
        .execute(&mut *tx)
        .await?;
    Ok(GroupRemains {
        artifact_keys,
        pages,
    })
}

/// Which worker rows a deletion takes (R3).
#[derive(Clone, Copy)]
pub enum WorkerRows<'a> {
    Threads(&'a [String]),
    Bot(&'a str),
    Space(&'a str),
}

/// Delete the worker's rows the foreign keys leave
/// behind: `rakazo_runs` and the `run:<id>` jobs of the
/// affected runs. For threads this includes the runs of
/// conversations the thread started (background helpers
/// hang from its messages, on their own threads).
pub async fn delete_worker_rows(
    tx: &mut PgConnection,
    rows: WorkerRows<'_>,
) -> Result<(), sqlx::Error> {
    let (run_ids, mirror_sql): (Vec<String>, _) = match rows {
        WorkerRows::Threads(thread_ids) => {
            let ids = sqlx::query_scalar::<_, String>(
                r#"SELECT id FROM runs
                   WHERE "threadId" = ANY($1)
                      OR (trigger = $2 AND "sourceMessageId" IN
                          (SELECT id FROM messages WHERE "threadId" = ANY($1)))"#,
            )
            .bind(thread_ids)
            .bind(rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER)
            .fetch_all(&mut *tx)
            .await?;
            (ids.clone(), (thread_ids.to_vec(), ids))
        }
        WorkerRows::Bot(bot_id) => {
            let ids = sqlx::query_scalar::<_, String>(
                r#"SELECT id FROM runs WHERE "botId" = $1"#,
            )
            .bind(bot_id)
            .fetch_all(&mut *tx)
            .await?;
            (ids.clone(), (Vec::<String>::new(), ids))
        }
        WorkerRows::Space(space_id) => {
            let ids = sqlx::query_scalar::<_, String>(
                r#"SELECT id FROM runs WHERE "spaceId" = $1"#,
            )
            .bind(space_id)
            .fetch_all(&mut *tx)
            .await?;
            (ids.clone(), (Vec::<String>::new(), ids))
        }
    };
    let (thread_ids, mirror_run_ids) = mirror_sql;
    if !thread_ids.is_empty() {
        sqlx::query(r#"DELETE FROM rakazo_runs WHERE thread_id = ANY($1)"#)
            .bind(&thread_ids)
            .execute(&mut *tx)
            .await?;
    }
    match rows {
        WorkerRows::Bot(bot_id) => {
            sqlx::query(r#"DELETE FROM rakazo_runs WHERE bot_id = $1"#)
                .bind(bot_id)
                .execute(&mut *tx)
                .await?;
        }
        WorkerRows::Space(space_id) => {
            sqlx::query(r#"DELETE FROM rakazo_runs WHERE space_id = $1"#)
                .bind(space_id)
                .execute(&mut *tx)
                .await?;
        }
        WorkerRows::Threads(_) => {}
    }
    if !mirror_run_ids.is_empty() {
        sqlx::query(r#"DELETE FROM rakazo_runs WHERE run_id = ANY($1)"#)
            .bind(&mirror_run_ids)
            .execute(&mut *tx)
            .await?;
    }
    if !run_ids.is_empty() {
        let keys: Vec<String> = run_ids.iter().map(|id| format!("run:{id}")).collect();
        sqlx::query(r#"DELETE FROM rakazo_jobs WHERE key = ANY($1)"#)
            .bind(&keys)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}
