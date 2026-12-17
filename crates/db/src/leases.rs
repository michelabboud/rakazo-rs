//! Row leases (MTG-1 core, needed by ORG-7): one holder
//! at a time under a fencing token, renewed while the
//! work runs, released when it settles. TS source:
//! `packages/db/src/database/leases.ts` (`withLease`,
//! `assertLeaseHeld`).
//!
//! The caller checks `HeldLease::lost` (or asserts the
//! lease inside a transaction) between its steps: a lost
//! lease, like TS's abort signal, ends the attempt there.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::{PgConnection, PgPool, Row};

/// Why a lease could not be taken or was lost (TS
/// `LeaseHeldError` / `LeaseLostError`).
#[derive(Debug, thiserror::Error)]
pub enum LeaseError {
    #[error("Another process holds the lease on {0}")]
    Held(String),
    #[error("Lost the lease on {0}")]
    Lost(String),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub type LeaseResult<T> = Result<T, LeaseError>;

/// A held lease: its key and fence, and whether the
/// renewal loop has given up on it.
#[derive(Clone, Debug)]
pub struct HeldLease {
    pub key: String,
    pub fence: i64,
    lost: Arc<AtomicBool>,
}

impl HeldLease {
    /// Whether the lease is known lost (a renewal could
    /// not land in time, or the renewal hook refused).
    pub fn lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    /// TS `throwIfAborted` on the lease signal.
    pub fn assert_live(&self) -> LeaseResult<()> {
        if self.lost() {
            Err(LeaseError::Lost(self.key.clone()))
        } else {
            Ok(())
        }
    }
}

const TAKE_SQL: &str = r#"
    INSERT INTO "leases" ("key", "fence", "expiresAt")
    VALUES ($1, nextval('leases_fence_seq'),
            clock_timestamp() + $2::float8 * interval '1 millisecond')
    ON CONFLICT ("key") DO UPDATE
      SET "fence" = EXCLUDED."fence", "expiresAt" = EXCLUDED."expiresAt"
      WHERE "leases"."expiresAt" <= clock_timestamp()
    RETURNING "fence""#;

const RENEW_SQL: &str = r#"
    UPDATE "leases"
    SET "expiresAt" = clock_timestamp() + $3::float8 * interval '1 millisecond'
    WHERE "key" = $1 AND "fence" = $2 AND "expiresAt" > clock_timestamp()
    RETURNING 1"#;

const RELEASE_SQL: &str = r#"DELETE FROM "leases" WHERE "key" = $1 AND "fence" = $2"#;

/// TS `assertLeaseHeld`: locks the lease row until the
/// transaction ends, so no other process takes it before
/// the transaction's writes commit.
pub async fn assert_held(conn: &mut PgConnection, lease: &HeldLease) -> LeaseResult<()> {
    let rows = sqlx::query(
        r#"SELECT 1 FROM "leases"
            WHERE "key" = $1 AND "fence" = $2 AND "expiresAt" > clock_timestamp()
            FOR SHARE"#,
    )
    .bind(&lease.key)
    .bind(lease.fence)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Err(LeaseError::Lost(lease.key.clone()));
    }
    Ok(())
}

async fn renew(pool: &PgPool, key: &str, fence: i64, ttl_ms: f64) -> Result<bool, sqlx::Error> {
    let rows = sqlx::query(RENEW_SQL)
        .bind(key)
        .bind(fence)
        .bind(ttl_ms)
        .fetch_all(pool)
        .await?;
    Ok(!rows.is_empty())
}

/// Run `work` while this process alone holds `key`.
/// `on_renew` runs after each renewal (ORG-7 keeps the
/// space's deletion claim fresh there); `Ok(false)` or a
/// renewal that cannot land before the lease would lapse
/// marks the lease lost, which the work observes through
/// `HeldLease::lost` / `assert_held`. The lease is
/// released when the work settles.
pub async fn with_lease<F, Fut, G, GFut, T, E>(
    pool: &PgPool,
    key: &str,
    ttl: Duration,
    on_renew: G,
    work: F,
) -> Result<T, E>
where
    F: FnOnce(HeldLease) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    E: From<LeaseError>,
    G: Fn() -> GFut + Send + Sync + 'static,
    GFut: std::future::Future<Output = Result<bool, sqlx::Error>> + Send,
{
    let ttl_ms = ttl.as_millis() as f64;
    let taken = sqlx::query(TAKE_SQL)
        .bind(key)
        .bind(ttl_ms)
        .fetch_optional(pool)
        .await
        .map_err(|error| E::from(LeaseError::Database(error)))?;
    let Some(row) = taken else {
        return Err(E::from(LeaseError::Held(key.to_owned())));
    };
    let fence: i64 = row
        .try_get("fence")
        .map_err(|error| E::from(LeaseError::Database(error)))?;
    let lost = Arc::new(AtomicBool::new(false));
    let lease = HeldLease {
        key: key.to_owned(),
        fence,
        lost: Arc::clone(&lost),
    };

    let stop = Arc::new(AtomicBool::new(false));
    let renewer = {
        let pool = pool.clone();
        let key = key.to_owned();
        let lost = Arc::clone(&lost);
        let stop = Arc::clone(&stop);
        let on_renew = Arc::new(on_renew);
        tokio::spawn(async move {
            let every = ttl / 5;
            let mut kept_until = tokio::time::Instant::now() + ttl - every;
            loop {
                // Sleep in short slices so settling work
                // releases the renewal loop at once rather
                // than a whole renewal interval later.
                let until = tokio::time::Instant::now() + every;
                loop {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let now = tokio::time::Instant::now();
                    if now >= until {
                        break;
                    }
                    tokio::time::sleep(std::cmp::min(
                        until - now,
                        Duration::from_millis(100),
                    ))
                    .await;
                }
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let sent_at = tokio::time::Instant::now();
                let renewed = match renew(&pool, &key, fence, ttl_ms).await {
                    Ok(false) => {
                        lost.store(true, Ordering::SeqCst);
                        return;
                    }
                    Ok(true) => match on_renew().await {
                        Ok(true) => true,
                        // Refused: the attempt is lost (TS
                        // `onRenew` returning false). A failed
                        // hook is retried until the deadline,
                        // like a failed renewal.
                        Ok(false) => {
                            lost.store(true, Ordering::SeqCst);
                            return;
                        }
                        Err(_) => false,
                    },
                    Err(_) => false,
                };
                if renewed {
                    kept_until = sent_at + ttl - every;
                } else if tokio::time::Instant::now() >= kept_until {
                    lost.store(true, Ordering::SeqCst);
                    return;
                }
                if stop.load(Ordering::SeqCst) {
                    return;
                }
            }
        })
    };

    let result = work(lease.clone()).await;
    stop.store(true, Ordering::SeqCst);
    let _ = renewer.await;
    if let Err(error) = sqlx::query(RELEASE_SQL)
        .bind(&lease.key)
        .bind(lease.fence)
        .execute(pool)
        .await
    {
        tracing::error!(key = %lease.key, fence = lease.fence, %error, "lease release failed");
    }
    result
}
