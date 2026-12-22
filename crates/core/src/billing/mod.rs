//! Billing helpers shared across crates (BIL-15):
//! reading amounts out of page text, and the spending
//! limit's period starts and money text. TS root:
//! `packages/core/src/billing/spending.ts`.

pub mod page_amount;
pub mod spending_text;

pub use page_amount::{PageAmount, parse_limit_input, parse_page_amount};
pub use spending_text::{
    format_minor_amount, format_minor_amount_code, over_limit_text, spending_period_start,
    unchecked_text,
};
