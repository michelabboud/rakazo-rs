//! The purchase gate's pure pieces (BIL-18 A1/A4-A6):
//! what to ask the page (`probe`), what was approved
//! (`approval`), and the card shown for it (`card`).
//! TS root: `packages/adapters/src/payments/
//! purchase-gate.ts`.

pub mod approval;
pub mod card;
pub mod probe;

pub use approval::{
    AmountSource, PURCHASE_CHECKED_TOOLS, PurchaseApproval, PurchaseItem, page_text,
    purchase_approval_of, with_items,
};
pub use card::{PurchaseCard, purchase_card};
pub use probe::{PurchaseProbe, purchase_probe};
