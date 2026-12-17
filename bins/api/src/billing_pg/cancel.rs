//! Subscription cancellation (BIL-11, X1–X3): the two
//! functions organization and account deletion call.
//! TS root: `apps/api/src/billing/billing.ts`
//! (`cancel`, `cancelForDeletedUser`).

use rakazo_db::billing::{
    CheckoutLeaseOptions, billing_account_for_organization, owned_billing_accounts,
    release_byok_trial_checkouts_tx, with_checkout_lease,
};

use super::checkout::{ActionError, conflict, map_account};
use super::BillingPg;

impl BillingPg {
    /// X1/X2: cancel every subscription of the
    /// organization under its checkout lease, then
    /// release the trial holds. An expected customer
    /// that is not the stored one conflicts; no
    /// account is a no-op.
    pub async fn cancel_organization_subscriptions(
        &self,
        organization_id: &str,
        expected_customer_id: Option<&str>,
    ) -> Result<(), ActionError> {
        let service = self.clone();
        let organization_id = organization_id.to_owned();
        let expected = expected_customer_id.map(str::to_owned);
        with_checkout_lease(
            self.pool(),
            &organization_id,
            CheckoutLeaseOptions::default(),
            |under_lease| {
                let service = service.clone();
                let organization_id = organization_id.clone();
                let expected = expected.clone();
                let under_lease = under_lease.clone();
                async move {
                    let account =
                        billing_account_for_organization(service.pool(), &organization_id)
                            .await
                            .map_err(map_account)?;
                    if let Some(expected) = &expected
                        && account
                            .as_ref()
                            .is_none_or(|row| row.customer_id != *expected)
                    {
                        return Err(ActionError::Rpc(conflict(
                            "The billing account changed. Preview the cancellation again.",
                        )));
                    }
                    let Some(account) = account else {
                        return Ok(());
                    };
                    if let Some(provider) = service.provider() {
                        provider
                            .cancel_customer_subscriptions(account.customer_id.clone())
                            .await?;
                        service.sync(&account.customer_id).await?;
                    }
                    let held_org = organization_id.clone();
                    under_lease
                        .run(async move |conn| {
                            release_byok_trial_checkouts_tx(conn, &held_org).await
                        })
                        .await?;
                    Ok(())
                }
            },
            |()| async move { Ok::<(), ActionError>(()) },
        )
        .await
    }

    /// X3: cancel the subscriptions of every
    /// organization the deleted user owns alone.
    pub async fn cancel_for_deleted_user(&self, user_id: &str) -> Result<(), ActionError> {
        let accounts = owned_billing_accounts(self.pool(), user_id)
            .await
            .map_err(map_account)?;
        for account in accounts {
            self.cancel_organization_subscriptions(&account.organization_id, None)
                .await?;
        }
        Ok(())
    }
}
