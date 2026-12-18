//! The production `Render`: one helper child, one outstanding
//! call, respawn on any failure (PAG-5 H5–H8, H11). A timeout,
//! a partial frame, a stream close, an oversize header or a
//! bad frame kills the child; the next call spawns a fresh one.
//! Replies with another call's id are dropped (at most three
//! before the child is killed as misbehaving).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::process::{HelperHandle, helper_env};
use crate::protocol::{FrameReader, encode_request};

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    /// No helper could answer; nothing was decided.
    #[error("render helper unavailable")]
    Unavailable,
    /// The input is at fault, with TS's text.
    #[error("{0}")]
    Rejected(String),
    /// The helper spoke nonsense; the child was killed.
    #[error("render helper protocol failure: {0}")]
    Protocol(String),
}

/// One scripted reply for `FakeRender`.
#[derive(Clone)]
pub struct FakeOutcome {
    pub value: Value,
    pub parts: Vec<Vec<u8>>,
}

impl FakeOutcome {
    pub fn value(value: Value) -> Self {
        Self {
            value,
            parts: Vec::new(),
        }
    }

    pub fn parts(parts: Vec<Vec<u8>>) -> Self {
        Self {
            value: Value::Null,
            parts,
        }
    }
}

/// In-process `Render` double: scripted outcomes per operation,
/// `Unavailable` when nothing is scripted. Tests that need real
/// output use the bundled helper subprocess instead.
#[derive(Default)]
pub struct FakeRender {
    scripts: Mutex<HashMap<String, VecDeque<Result<FakeOutcome, RenderError>>>>,
    calls: Mutex<Vec<String>>,
}

impl FakeRender {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn script(&self, op: &str, outcome: Result<FakeOutcome, RenderError>) {
        self.scripts
            .lock()
            .await
            .entry(op.to_owned())
            .or_default()
            .push_back(outcome);
    }

    pub async fn calls(&self) -> Vec<String> {
        self.calls.lock().await.clone()
    }

    async fn take(&self, op: &str) -> Result<FakeOutcome, RenderError> {
        self.calls.lock().await.push(op.to_owned());
        let scripted = {
            let mut scripts = self.scripts.lock().await;
            scripts.get_mut(op).and_then(VecDeque::pop_front)
        };
        match scripted {
            Some(outcome) => outcome,
            None => Err(RenderError::Unavailable),
        }
    }
}

#[async_trait]
impl crate::Render for FakeRender {
    async fn check_page(&self, _source: &str) -> Result<crate::PageCheck, RenderError> {
        let outcome = self.take("check_page").await?;
        crate::ops::page_check_from_value(&outcome.value)
    }
    async fn viewer_code(&self, _source: &str) -> Result<String, RenderError> {
        let outcome = self.take("viewer_code").await?;
        crate::ops::string_from_value(&outcome.value)
    }
    async fn app_icon(&self, _icon: &crate::AppIcon) -> Result<Vec<u8>, RenderError> {
        let outcome = self.take("app_icon").await?;
        crate::ops::part_from_outcome(&outcome, 0)
    }
    async fn page_picture(&self, _bytes: &[u8]) -> Result<crate::PagePicture, RenderError> {
        let outcome = self.take("page_picture").await?;
        crate::ops::page_picture_from_outcome(&outcome)
    }
    async fn mark_up(
        &self,
        _request: &crate::MarkUpRequest<'_>,
    ) -> Result<crate::MarkedPicture, RenderError> {
        let outcome = self.take("mark_up").await?;
        crate::ops::marked_picture_from_outcome(&outcome)
    }
    async fn model_picture(
        &self,
        _bytes: &[u8],
        _mime: &str,
    ) -> Result<Option<crate::ModelPicture>, RenderError> {
        let outcome = self.take("model_picture").await?;
        crate::ops::model_picture_from_outcome(&outcome)
    }
    async fn edit_picture(
        &self,
        _bytes: &[u8],
        _mime: &str,
    ) -> Result<crate::EditedPicture, RenderError> {
        let outcome = self.take("edit_picture").await?;
        crate::ops::edited_picture_from_outcome(&outcome)
    }
    async fn site_icon(&self, _bytes: &[u8]) -> Result<Option<String>, RenderError> {
        let outcome = self.take("site_icon").await?;
        Ok(outcome.value.as_str().map(str::to_owned))
    }
    async fn icon_links(&self, _html: &str, _page_url: &str) -> Result<Vec<String>, RenderError> {
        let outcome = self.take("icon_links").await?;
        crate::ops::string_list_from_value(&outcome.value)
    }
    async fn plot(
        &self,
        _spec: &Value,
        _data: Option<&[Value]>,
    ) -> Result<crate::PlotOutput, RenderError> {
        let outcome = self.take("plot").await?;
        crate::ops::plot_from_outcome(&outcome)
    }
    async fn plot_catalog(&self, _query: Option<&str>) -> Result<Value, RenderError> {
        let outcome = self.take("plot_catalog").await?;
        Ok(outcome.value)
    }
    async fn web_text(
        &self,
        _bytes: &[u8],
        _content_type: Option<&str>,
        _url: &str,
    ) -> Result<crate::WebText, RenderError> {
        let outcome = self.take("web_text").await?;
        crate::ops::web_text_from_value(&outcome.value)
    }
    async fn decode_text(
        &self,
        _bytes: &[u8],
        _content_type: Option<&str>,
    ) -> Result<String, RenderError> {
        let outcome = self.take("decode_text").await?;
        crate::ops::string_from_value(&outcome.value)
    }
    async fn search_results(
        &self,
        _bytes: &[u8],
        _content_type: Option<&str>,
        _max: usize,
    ) -> Result<crate::SearchOutcome, RenderError> {
        let outcome = self.take("search_results").await?;
        crate::ops::search_outcome_from_value(&outcome.value)
    }
    async fn registrable_domain(&self, _host: &str) -> Result<Option<String>, RenderError> {
        let outcome = self.take("registrable_domain").await?;
        Ok(outcome.value.as_str().map(str::to_owned))
    }
    async fn mail_text(
        &self,
        _html: &str,
        _omit_selector: &str,
    ) -> Result<crate::MailText, RenderError> {
        let outcome = self.take("mail_text").await?;
        crate::ops::mail_text_from_value(&outcome.value)
    }
}

/// The production client. One child, serialized calls.
pub struct HelperClient {
    dir: Option<PathBuf>,
    node_program: String,
    handle: Mutex<Option<HelperHandle>>,
    reader: Mutex<FrameReader>,
    next_id: AtomicU64,
}

impl HelperClient {
    /// From the environment (`RAKAZO_RENDER_HELPER_DIR`,
    /// `RAKAZO_RENDER_NODE`); no directory means every call is
    /// `Unavailable` until one is configured (H11).
    pub fn from_env() -> Arc<Self> {
        let (dir, node_program) = helper_env();
        Arc::new(Self {
            dir,
            node_program,
            handle: Mutex::new(None),
            reader: Mutex::new(FrameReader::new()),
            next_id: AtomicU64::new(1),
        })
    }

    pub fn new(dir: PathBuf, node_program: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            dir: Some(dir),
            node_program: node_program.into(),
            handle: Mutex::new(None),
            reader: Mutex::new(FrameReader::new()),
            next_id: AtomicU64::new(1),
        })
    }

    async fn ensure_handle(&self) -> Result<(), RenderError> {
        let mut slot = self.handle.lock().await;
        if slot.is_some() {
            return Ok(());
        }
        let Some(dir) = self.dir.as_deref() else {
            return Err(RenderError::Unavailable);
        };
        match HelperHandle::spawn(dir, &self.node_program).await {
            Ok(handle) => {
                tracing::info!(version = %handle.version, dir = %dir.display(), "render helper started");
                *slot = Some(handle);
                *self.reader.lock().await = FrameReader::new();
                Ok(())
            }
            Err(err) => {
                tracing::warn!(error = %err, dir = %dir.display(), "render helper unavailable");
                Err(RenderError::Unavailable)
            }
        }
    }

    async fn drop_handle(&self) {
        let mut slot = self.handle.lock().await;
        if let Some(mut handle) = slot.take() {
            handle.kill().await;
        }
    }

    /// One framed call. `timeout` bounds the whole exchange;
    /// a late reply kills the child (its frame must never
    /// answer the next call).
    pub async fn call(
        &self,
        op: &str,
        args: Value,
        parts: Vec<Vec<u8>>,
        timeout: Duration,
    ) -> Result<(Value, Vec<Vec<u8>>), RenderError> {
        self.ensure_handle().await?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let frame = encode_request(id, op, &args, &parts);
        let exchange = self.exchange(id, frame);
        match tokio::time::timeout(timeout, exchange).await {
            Ok(result) => result,
            Err(_) => {
                // The late reply would poison the next call;
                // the child dies with the call.
                self.drop_handle().await;
                Err(RenderError::Unavailable)
            }
        }
    }

    async fn exchange(
        &self,
        id: u64,
        frame: Vec<u8>,
    ) -> Result<(Value, Vec<Vec<u8>>), RenderError> {
        {
            let mut slot = self.handle.lock().await;
            let Some(handle) = slot.as_mut() else {
                return Err(RenderError::Unavailable);
            };
            if handle.stdin().write_all(&frame).await.is_err() {
                drop(slot);
                self.drop_handle().await;
                return Err(RenderError::Unavailable);
            }
        }
        let mut mismatches = 0usize;
        let mut chunk = [0u8; 64 * 1024];
        loop {
            let incoming = {
                let mut slot = self.handle.lock().await;
                let Some(handle) = slot.as_mut() else {
                    return Err(RenderError::Unavailable);
                };
                handle.stdout().read(&mut chunk).await
            };
            let count = match incoming {
                Ok(0) | Err(_) => {
                    self.drop_handle().await;
                    return Err(RenderError::Unavailable);
                }
                Ok(count) => count,
            };
            let decoded = {
                let mut reader = self.reader.lock().await;
                reader.push(&chunk[..count])
            };
            let frame = match decoded {
                Ok(Some(frame)) => frame,
                Ok(None) => continue,
                Err(err) => {
                    self.drop_handle().await;
                    return Err(RenderError::Protocol(err.to_string()));
                }
            };
            if frame.id != id {
                mismatches += 1;
                if mismatches > 3 {
                    self.drop_handle().await;
                    return Err(RenderError::Protocol(
                        "helper answered with foreign frame ids".into(),
                    ));
                }
                continue;
            }
            if frame.ok {
                return Ok((frame.value, frame.parts));
            }
            return Err(RenderError::Rejected(
                frame.error.unwrap_or_else(|| "render rejected".to_owned()),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Render;
    use serde_json::json;

    #[tokio::test]
    async fn fake_unscripted_is_unavailable() {
        let fake = FakeRender::new();
        assert!(matches!(
            fake.check_page("x").await,
            Err(RenderError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn fake_scripts_replies_and_records_calls() {
        let fake = FakeRender::new();
        fake.script(
            "viewer_code",
            Ok(FakeOutcome::value(json!("compiled"))),
        )
        .await;
        assert_eq!(fake.viewer_code("src").await.unwrap(), "compiled");
        assert_eq!(fake.calls().await, vec!["viewer_code"]);
    }
}
