//! The render boundary (PAG-5): a `Render` trait whose
//! production implementation (`HelperClient`) drives the Node
//! helper in `render-helper/` over length-framed JSON, plus the
//! pure pieces — live bindings from the page-sources comment
//! and the page icon catalogue — that need no process.
//!
//! The helper child is replaceable part by part: one operation
//! at a time can move to Rust without touching callers.

pub mod client;
pub mod icons;
pub mod live_bindings;
pub mod ops;
pub mod process;
pub mod protocol;

pub use client::{FakeRender, HelperClient, RenderError};
pub use icons::is_page_icon;
pub use live_bindings::{LiveBindingsError, page_live_bindings};
pub use ops::{
    AppIcon, AppIconShape, EditedPicture, MailText, MarkUpRequest, MarkedPicture, ModelPicture,
    PageCheck, PagePicture, PlotOutput, SearchHit, SearchOutcome, WebText,
};

/// The built viewer page runtime (`page-runtime.js`), bundled
/// from the vendored TS sources by `render-helper/build.mjs`.
pub const PAGE_RUNTIME_JS: &[u8] = include_bytes!("../assets/page-runtime.js");
/// The built chart block runtime (`chart-runtime.js`).
pub const CHART_RUNTIME_JS: &[u8] = include_bytes!("../assets/chart-runtime.js");
/// The pinned mermaid bundle, served to viewers verbatim.
pub const MERMAID_MIN_JS: &[u8] = include_bytes!("../assets/mermaid.min.js");
/// The page kit guide text, as the bot reads it.
pub const PAGE_KIT_GUIDE: &str = include_str!("../assets/page-kit-guide.txt");
/// The plot tool guide text.
pub const PLOT_TOOL_GUIDE: &str = include_str!("../assets/plot-guide.txt");

/// One render operation. Every error is either `Unavailable`
/// (no helper could answer; nothing was decided) or `Rejected`
/// (the input is at fault, with TS's text).
#[async_trait::async_trait]
pub trait Render: Send + Sync {
    async fn check_page(&self, source: &str) -> Result<PageCheck, RenderError>;
    async fn viewer_code(&self, source: &str) -> Result<String, RenderError>;
    async fn app_icon(&self, icon: &AppIcon) -> Result<Vec<u8>, RenderError>;
    async fn page_picture(&self, bytes: &[u8]) -> Result<PagePicture, RenderError>;
    async fn mark_up(&self, request: &MarkUpRequest<'_>) -> Result<MarkedPicture, RenderError>;
    async fn model_picture(
        &self,
        bytes: &[u8],
        mime: &str,
    ) -> Result<Option<ModelPicture>, RenderError>;
    async fn edit_picture(&self, bytes: &[u8], mime: &str) -> Result<EditedPicture, RenderError>;
    async fn site_icon(&self, bytes: &[u8]) -> Result<Option<String>, RenderError>;
    async fn icon_links(&self, html: &str, page_url: &str) -> Result<Vec<String>, RenderError>;
    async fn plot(
        &self,
        spec: &serde_json::Value,
        data: Option<&[serde_json::Value]>,
    ) -> Result<PlotOutput, RenderError>;
    async fn plot_catalog(&self, query: Option<&str>) -> Result<serde_json::Value, RenderError>;
    async fn web_text(
        &self,
        bytes: &[u8],
        content_type: Option<&str>,
        url: &str,
    ) -> Result<WebText, RenderError>;
    async fn decode_text(
        &self,
        bytes: &[u8],
        content_type: Option<&str>,
    ) -> Result<String, RenderError>;
    async fn search_results(
        &self,
        bytes: &[u8],
        content_type: Option<&str>,
        max: usize,
    ) -> Result<SearchOutcome, RenderError>;
    async fn registrable_domain(&self, host: &str) -> Result<Option<String>, RenderError>;
    async fn mail_text(
        &self,
        html: &str,
        omit_selector: &str,
    ) -> Result<MailText, RenderError>;
}
