//! Which connection governs each provider and model slot in this
//! Space, and the kind of its secret (MOD-5 M1-M4).
//!
//! TS source: `modelCredentialAuthKindsForSpace` in
//! `packages/adapters/src/models/model-selection.ts`. Refused
//! providers are filtered before any secret is opened; each needed
//! secret opens once per request; an unreadable model-specific
//! secret reads as disconnected and blocks the provider fallback,
//! while an unreadable provider secret simply leaves the slot
//! absent. A store that does not answer fails the call.

use std::collections::HashMap;

use rakazo_adapters::models::catalog::CatalogAuthKind;
use rakazo_adapters::models::live_catalog::CatalogSpaceAuth;
use rakazo_contracts::model_secret::StoredModelSecret;
use rakazo_contracts::models::ModelSettings;

/// The auth kinds and governing secrets of one Space catalog read.
#[derive(Clone, Default)]
pub struct SpaceAuth {
    pub by_provider: HashMap<String, CatalogAuthKind>,
    pub by_model: HashMap<String, HashMap<String, CatalogAuthKind>>,
    pub secret_id_by_provider: HashMap<String, String>,
    pub secret_id_by_model: HashMap<String, HashMap<String, String>>,
    /// Per-model settings of each opened secret, by secret id.
    pub settings_by_secret: HashMap<String, HashMap<String, ModelSettings>>,
    /// The hosted-credits provider, when credits are on and funded.
    pub managed_provider: Option<String>,
    /// Every provider with funded credits the allow list permits.
    pub managed_providers: Vec<String>,
    /// Whether credit offerings are configured at all.
    pub credits_configured: bool,
    /// Plaintexts opened for this request, by secret id.
    pub opened: HashMap<String, StoredModelSecret>,
    /// Ciphertexts read for this request, by secret id.
    pub ciphertexts: HashMap<String, String>,
}

impl SpaceAuth {
    /// The adapters-side view the live merges read.
    pub fn catalog_auth(&self) -> CatalogSpaceAuth {
        CatalogSpaceAuth {
            by_provider: self.by_provider.clone(),
            by_model: self.by_model.clone(),
            secret_id_by_provider: self.secret_id_by_provider.clone(),
            secret_id_by_model: self.secret_id_by_model.clone(),
        }
    }

    /// The opened secret of one connection, when it was read.
    pub fn secret(&self, secret_id: &str) -> Option<&StoredModelSecret> {
        self.opened.get(secret_id)
    }

    /// Whether this entry would run on Rakazo credits (TS
    /// `runsOnHostedCredits`): a managed provider with no governing
    /// member connection at either slot.
    pub fn runs_on_hosted_credits(&self, provider: &str, model_id: &str) -> bool {
        let managed = self.managed_provider.as_deref() == Some(provider)
            || self.managed_providers.iter().any(|owner| owner == provider);
        managed
            && !self
                .secret_id_by_model
                .get(provider)
                .is_some_and(|models| models.contains_key(model_id))
            && !self.secret_id_by_provider.contains_key(provider)
    }
}

pub(crate) fn kind_of(secret: &StoredModelSecret) -> CatalogAuthKind {
    match secret {
        StoredModelSecret::ApiKey { .. } => CatalogAuthKind::ApiKey,
        StoredModelSecret::Oauth { .. } => CatalogAuthKind::Oauth,
        StoredModelSecret::OpenAiCompatible { .. } => CatalogAuthKind::OpenaiCompatible,
        StoredModelSecret::Cli { .. } => CatalogAuthKind::Cli,
    }
}

