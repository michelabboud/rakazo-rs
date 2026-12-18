//! Saved model connections: which connection serves a model, and the
//! settings that go with it.
//!
//! TS sources: `models/model-selection.ts`, `models/model-secret.ts`
//! (consumed through contracts), `packages/db/src/models/model-credentials.ts`
//! (row order and provider filters), and the connection handlers in
//! `apps/api/src/models/model-credentials.ts` (this module's callers
//! live in `bins/api/src/models_pg/`).

pub mod choose;
pub mod rows;
pub mod serve;

pub use choose::{
    choose_model_credential, default_model_credential_candidates, provider_filter_ids,
    ModelChoice, OrderedCredential, OrderedPreference,
};
pub use rows::{
    applied_role_primary, credentials_for_provider, credentials_of_user, credential_by_id,
    insert_credential, insert_secret, labels_taken, preferences_for_user, preference_for,
    replace_role_primary, role_choices, save_preference, secret_ciphertext,
    update_credential_label, update_credential_secret, update_secret_ciphertext,
    delete_credentials, delete_secret_if_unreferenced, CredentialRow, NewCredential,
    PreferenceRow, RoleChoiceRow, RoleTarget,
};
pub use serve::{serves_agents, settings_for, CardFacts, ModelFacts};
