//! Forgetting a deleted page link's sealed token (TS
//! `page-share-secrets.ts`): the row delete does not
//! reach a remote store, so once it commits the sealed
//! token is removed as well. Best effort: the link is
//! already dead, so a failure is only logged.

use std::sync::Arc;

use crate::row_cascade::PageShareSecret;
use crate::secrets::store::SecretStore;

/// Remove each forgotten link's token from the store;
/// failures are logged, never raised.
pub async fn forget_page_share_secrets(store: &Arc<SecretStore>, secrets: &[PageShareSecret]) {
    let mut handles = Vec::with_capacity(secrets.len());
    for secret in secrets {
        let store = Arc::clone(store);
        let reference = secret.ciphertext.clone();
        let record_id = secret.id.clone();
        handles.push(tokio::spawn(async move {
            store.delete(&reference, &record_id).await
        }));
    }
    for handle in handles {
        match handle.await {
            Ok(Err(error)) => {
                tracing::error!("page link secret cleanup: {error}");
            }
            Err(error) => {
                tracing::error!("page link secret cleanup task failed: {error}");
            }
            Ok(Ok(())) => {}
        }
    }
}
