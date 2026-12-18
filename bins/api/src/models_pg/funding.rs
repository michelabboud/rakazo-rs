//! Who pays for a call, from the billing side (MOD-5 M4, M10).
//!
//! TS sources: `hasHostedModelCredits` and
//! `availableModelCreditOfferings` in
//! `packages/adapters/src/models/model-selection.ts`, read through
//! the billing port. Until billing supplies the real port, the
//! no-funding implementation answers "none" everywhere, which is
//! exactly what the catalog reads treat as credits being off.

use rakazo_contracts::ids::Id;

/// One approved credit offering a funded provider can run.
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovedOffering {
    pub id: Id,
    pub provider: String,
    pub model_id: String,
    pub label: Option<String>,
}

/// The billing facts the space catalog reads.
pub trait ModelFunding: Send + Sync {
    /// The provider hosted credits run on, when credits are on.
    fn hosted_provider(&self) -> Option<String>;
    /// Providers the member holds funded credits for.
    fn funded_providers(&self, user_id: &str) -> Vec<String>;
    /// Approved offerings among funded providers.
    fn approved_offerings(&self, providers: &[String]) -> Vec<ApprovedOffering>;
}

/// No billing port wired: no hosted provider, nothing funded.
#[derive(Clone, Debug, Default)]
pub struct NoFunding;

impl ModelFunding for NoFunding {
    fn hosted_provider(&self) -> Option<String> {
        None
    }
    fn funded_providers(&self, _user_id: &str) -> Vec<String> {
        Vec::new()
    }
    fn approved_offerings(&self, _providers: &[String]) -> Vec<ApprovedOffering> {
        Vec::new()
    }
}
