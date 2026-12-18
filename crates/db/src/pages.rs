//! Pages on Postgres (PAG-1): the owned-page library the
//! `pages.*` procedures read and write. TS
//! `apps/api/src/content/pages.ts` and
//! `packages/db/src/pages/`.

mod access;
pub mod apps;
mod library;
mod signals;
pub mod state;

pub use access::{
    PageDetail, PageSummary, PageVersionDetail, page_detail, page_secret_ciphertext, require_page,
};
pub use library::{
    ListCursor, MAX_SIDEBAR_PINS, PinOutcome, RemovedPage, RemovedSecret, list_pages, pin_page,
    remove_page, rename_page,
};
pub use signals::{signal_page, signal_page_users};
