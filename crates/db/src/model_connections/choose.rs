//! Choosing which of a member's connections serves a model (H1, H2):
//! a pinned connection first, else the newest that serves the model.
//! The order is the TS credential order exactly: updatedAt desc,
//! createdAt desc, id desc.

use rakazo_contracts::models::stored_pi_provider_ids;

/// A connection row the choice reads, newest first.
pub trait OrderedCredential {
    fn credential_id(&self) -> &str;
    fn credential_provider(&self) -> &str;
    fn credential_updated_ms(&self) -> i64;
    fn credential_created_ms(&self) -> i64;
}

/// The provider filter VALUES for a provider id (D3): the single id,
/// or every stored id that canonicalizes to it.
pub fn provider_filter_ids(provider: &str) -> Vec<String> {
    stored_pi_provider_ids(provider)
}

/// Newest-first order (updatedAt desc, createdAt desc, id desc).
pub fn newest_first<T: OrderedCredential>(rows: &mut [T]) {
    rows.sort_by(|left, right| {
        right
            .credential_updated_ms()
            .cmp(&left.credential_updated_ms())
            .then_with(|| right.credential_created_ms().cmp(&left.credential_created_ms()))
            .then_with(|| right.credential_id().cmp(left.credential_id()))
    });
}

/// Candidates for a model's default connection, newest first.
pub fn default_model_credential_candidates<'a, T: OrderedCredential>(
    rows: &'a [T],
    provider: &str,
) -> Vec<&'a T> {
    let mut candidates: Vec<&T> = rows
        .iter()
        .filter(|row| provider_filter_ids(provider).contains(&row.credential_provider().to_owned()))
        .collect();
    candidates.sort_by(|left, right| {
        right
            .credential_updated_ms()
            .cmp(&left.credential_updated_ms())
            .then_with(|| {
                right
                    .credential_created_ms()
                    .cmp(&left.credential_created_ms())
            })
            .then_with(|| right.credential_id().cmp(left.credential_id()))
    });
    candidates
}

/// The connection that serves `provider`/`modelId` (H2): the pinned one
/// when it serves (or when no model is named), else the newest server.
/// `serves` decides serving per credential row.
pub fn choose_model_credential<'a, T: OrderedCredential>(
    rows_in_newest_order: &'a [T],
    provider: &str,
    model_id: Option<&str>,
    pinned_credential_id: Option<&str>,
    serves: &dyn Fn(&T, Option<&str>) -> bool,
) -> Option<&'a T> {
    if let Some(pinned) = pinned_credential_id {
        if let Some(row) = rows_in_newest_order
            .iter()
            .find(|row| row.credential_id() == pinned)
            && (model_id.is_none() || serves(row, model_id))
        {
            return Some(row);
        }
    }
    let model_id = model_id?;
    rows_in_newest_order
        .iter()
        .find(|row| row.credential_provider() == provider && serves(row, Some(model_id)))
}
