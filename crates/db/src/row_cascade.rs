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
    Bot(&'a str),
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
            PageFilter::Bot(bot_id) => {
                builder.push(format!(r#"{alias}."botId" = "#));
                builder.push_bind(bot_id.to_owned());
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

/// What deleting a space leaves behind for the caller
/// to remove after commit (ORG-7): the stored artifact
/// and page-image keys, the computer homes, and the
/// page-share secrets whose rows went.
#[derive(Clone, Debug, Default)]
pub struct SpaceFiles {
    pub artifact_keys: Vec<String>,
    pub home_keys: Vec<String>,
    pub page_share_secrets: Vec<PageShareSecret>,
}

/// Delete one space row and everything the foreign
/// keys leave behind (share secrets via R2 above, the
/// worker's runs and jobs). The database removes the
/// rest by cascade, and the `shred_space_keys` trigger
/// the space's keys. Names are read in this transaction
/// before the row goes: afterwards nothing tells which
/// files and homes it had. TS `deleteClaimedSpace`'s
/// reads plus its delete.
pub async fn delete_space(tx: &mut PgConnection, space_id: &str) -> Result<SpaceFiles, sqlx::Error> {
    let artifact_rows = sqlx::query(
        r#"SELECT "storageKey" FROM artifacts WHERE "spaceId" = $1 ORDER BY id"#,
    )
    .bind(space_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut artifact_keys: Vec<String> = artifact_rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>("storageKey").ok())
        .collect();
    let pages = end_page_links(tx, PageFilter::Space(space_id)).await?;
    artifact_keys.extend(pages.image_keys.iter().cloned());
    let home_rows = sqlx::query(
        r#"SELECT "homeKey" FROM computers WHERE "spaceId" = $1 ORDER BY id"#,
    )
    .bind(space_id)
    .fetch_all(&mut *tx)
    .await?;
    let home_keys: Vec<String> = home_rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>("homeKey").ok())
        .collect();
    delete_worker_rows(tx, WorkerRows::Space(space_id)).await?;
    sqlx::query(r#"DELETE FROM spaces WHERE id = $1"#)
        .bind(space_id)
        .execute(&mut *tx)
        .await?;
    Ok(SpaceFiles {
        artifact_keys,
        home_keys,
        page_share_secrets: pages.share_secrets,
    })
}
