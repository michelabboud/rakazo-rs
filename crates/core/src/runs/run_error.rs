//! Run refusal texts for hosted model calls (BIL-3, K1).
//! Source: `packages/core/src/runs/run-error.ts`.

/// A deployment model run while the organization has not
/// chosen Rakazo credits.
pub const HOSTED_MODEL_CREDITS_REQUIRED: &str =
    "Connect your own API key in Models or choose Rakazo credits in Billing.";

/// A metered model call the organization's Rakazo credits
/// cannot cover.
pub const MODEL_CREDITS_EXHAUSTED: &str =
    "Not enough model credits. Add credits in Billing or connect your own API key.";

/// A model Rakazo credits cannot price, so only the
/// member's own key can run it.
pub const MODEL_UNPRICED: &str =
    "This model has no reliable price. Connect your own API key to use it.";

/// An operator-set usage ceiling; buying credits does not
/// lift it.
pub const MODEL_CREDIT_CAP_REACHED: &str = "Usage limit reached. Contact support to continue.";

/// A run in a billing organization without a paid plan,
/// credits, or free period.
pub const MODEL_ACCESS_REQUIRED: &str = "Subscribe in Billing to keep running bots.";
