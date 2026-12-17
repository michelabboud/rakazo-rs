//! The checkout lease (BIL-8, L1–L4): one checkout,
//! cancellation, or plan change per organization at a
//! time, across API instances. TS source:
//! `apps/api/src/billing/checkout-lease.ts` (errors and
//! lock bounds from `packages/db/src/billing/billing.ts`).

use std::future::Future;
use std::time::Duration;

use sqlx::{PgConnection, PgPool};

use crate::leases::{self, HeldLease, LeaseError};

use super::AccountError;

/// Lease term and waiting bounds (L1): a 120 s lease,
/// polled every 250 ms for at most 120 s. Tests shorten
/// `wait` (and `term`) through the options.
#[derive(Clone, Copy, Debug)]
pub struct CheckoutLeaseOptions {
    pub term: Duration,
    pub poll: Duration,
    pub wait: Duration,
}

impl Default for CheckoutLeaseOptions {
    fn default() -> Self {
        CheckoutLeaseOptions {
            term: Duration::from_secs(120),
            poll: Duration::from_millis(250),
            wait: Duration::from_secs(120),
        }
    }
}

/// L2: bounds every lock wait in the transaction, so a
/// write stuck behind another lock fails and rolls back
/// instead of holding things up behind it.
pub async fn bound_lock_waits(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// L2: whether `error` is a lock wait that ran past the
/// bound `bound_lock_waits` sets (SQLSTATE 55P03).
pub fn is_lock_timeout(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(db) if db.code().as_deref() == Some("55P03")
    )
}

fn busy_if_lock_timeout(error: AccountError) -> AccountError {
    match error {
        AccountError::Db(inner) if is_lock_timeout(&inner) => AccountError::Busy,
        other => other,
    }
}

/// Runs writes in one transaction while the checkout
/// lease is held (L2): locks are bounded, the lease is
/// asserted under a shared lock, and a lock timeout or
/// a lost lease answers busy.
#[derive(Clone)]
pub struct UnderLease {
    pool: PgPool,
    lease: HeldLease,
}

impl UnderLease {
    /// One bounded transaction asserting the lease,
    /// then running `write`.
    pub async fn run<R, W>(&self, mut write: W) -> Result<R, AccountError>
    where
        W: AsyncFnMut(&mut PgConnection) -> Result<R, AccountError> + Send,
    {
        self.run_inner(&mut write).await.map_err(busy_if_lock_timeout)
    }

    async fn run_inner<R, W>(&self, write: &mut W) -> Result<R, AccountError>
    where
        W: AsyncFnMut(&mut PgConnection) -> Result<R, AccountError> + Send,
    {
        let mut tx = self.pool.begin().await?;
        bound_lock_waits(&mut tx).await?;
        self.assert_held(&mut tx).await?;
        let outcome = write(&mut tx).await;
        match outcome {
            Ok(value) => {
                tx.commit().await?;
                Ok(value)
            }
            Err(error) => {
                let _ = tx.rollback().await;
                Err(error)
            }
        }
    }

    async fn assert_only(&self) -> Result<(), AccountError> {
        let mut tx = self.pool.begin().await?;
        bound_lock_waits(&mut tx).await?;
        self.assert_held(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn assert_held(&self, tx: &mut PgConnection) -> Result<(), AccountError> {
        leases::assert_held(tx, &self.lease)
            .await
            .map_err(|error| match error {
                LeaseError::Lost(_) => AccountError::Busy,
                LeaseError::Held(_) => AccountError::Busy,
                LeaseError::Database(inner) => AccountError::Db(inner),
            })
    }
}

enum AttemptError<E> {
    Held,
    Work(E),
    Account(AccountError),
}

impl<E> From<LeaseError> for AttemptError<E> {
    fn from(error: LeaseError) -> Self {
        match error {
            LeaseError::Held(_) => AttemptError::Held,
            LeaseError::Lost(_) => AttemptError::Account(AccountError::Busy),
            LeaseError::Database(inner) => AttemptError::Account(AccountError::Db(inner)),
        }
    }
}

/// L1/L3/L4: run `work` holding the organization's
/// checkout lease (`billing-checkout:<org>`), retrying a
/// held lease every `poll` until `wait` passes, then
/// answering `AccountError::Busy`. Writes go through
/// the `UnderLease`; when the lease turns out lost
/// after the work, `discard` undoes its result before
/// the busy error is thrown.
pub async fn with_checkout_lease<T, E, F, Fut, D, DFut>(
    pool: &PgPool,
    organization_id: &str,
    options: CheckoutLeaseOptions,
    work: F,
    discard: D,
) -> Result<T, E>
where
    F: Fn(&UnderLease) -> Fut + Send + Sync,
    Fut: Future<Output = Result<T, E>> + Send,
    D: FnOnce(T) -> DFut,
    DFut: Future<Output = Result<(), E>> + Send,
    E: From<AccountError>,
{
    let key = format!("billing-checkout:{organization_id}");
    let deadline = tokio::time::Instant::now() + options.wait;
    let mut discard = Some(discard);
    loop {
        let attempt: Result<T, AttemptError<E>> = {
            let discard_slot = &mut discard;
            let under_pool = pool.clone();
            let work_ref = &work;
            leases::with_lease(
                pool,
                &key,
                options.term,
                || std::future::ready(Ok(true)),
                |lease| async move {
                    let under = UnderLease {
                        pool: under_pool,
                        lease,
                    };
                    let result = work_ref(&under).await.map_err(AttemptError::Work)?;
                    // A later cancellation that took the
                    // lease over must not hand back a
                    // session created after it (L3).
                    match under.assert_only().await {
                        Ok(()) => Ok(result),
                        Err(error) => {
                            let discard = discard_slot
                                .take()
                                .expect("discard runs once, on the executing attempt");
                            discard(result).await.map_err(AttemptError::Work)?;
                            Err(AttemptError::Account(error))
                        }
                    }
                },
            )
            .await
        };
        match attempt {
            Ok(value) => return Ok(value),
            Err(AttemptError::Held) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(options.poll).await;
            }
            Err(AttemptError::Held) => return Err(AccountError::Busy.into()),
            Err(AttemptError::Work(error)) => return Err(error),
            Err(AttemptError::Account(error)) => return Err(error.into()),
        }
    }
}
