//! The operation rows (PAG-5): typed arguments, per-operation
//! timeouts, and value mapping. The `*_from_*` helpers are
//! shared by the production client and `FakeRender`.

use std::time::Duration;

use rakazo_contracts::artifacts::{ImageMark, PageAbility, PageIconColor};
use serde_json::{Value, json};

use crate::RenderError;
use crate::client::{FakeOutcome, HelperClient};

/// `check_page` (15 s): passed carries the compiled viewer code
/// as `viewer_code` alone would produce it.
#[derive(Clone, Debug, PartialEq)]
pub enum PageCheck {
    Passed {
        code: String,
        abilities: Vec<PageAbility>,
        warnings: Vec<String>,
    },
    Failed {
        errors: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppIcon {
    pub id: String,
    pub icon: Option<String>,
    pub color: Option<PageIconColor>,
    pub size: u32,
    pub shape: AppIconShape,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppIconShape {
    Plate,
    Full,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PagePicture {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub hash: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug)]
pub struct MarkUpRequest<'a> {
    pub bytes: &'a [u8],
    pub marks: &'a [ImageMark],
    pub max_bytes: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MarkedPicture {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelPicture {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

pub type EditedPicture = ModelPicture;

#[derive(Clone, Debug, PartialEq)]
pub struct PlotOutput {
    pub svg: String,
    pub png: Vec<u8>,
    pub spec: Value,
    pub data: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WebText {
    pub title: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SearchOutcome {
    Hits(Vec<SearchHit>),
    Challenge,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MailText {
    pub original_text: String,
    pub text: String,
    pub filtered_text: String,
}

const TIMEOUT_DEFAULT: Duration = Duration::from_secs(15);
const TIMEOUT_WEB: Duration = Duration::from_secs(10);
const TIMEOUT_MAIL: Duration = Duration::from_secs(5);

fn protocol(message: impl Into<String>) -> RenderError {
    RenderError::Protocol(message.into())
}

pub(crate) fn string_from_value(value: &Value) -> Result<String, RenderError> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| protocol("expected a string value"))
}

pub(crate) fn string_list_from_value(value: &Value) -> Result<Vec<String>, RenderError> {
    let Some(items) = value.as_array() else {
        return Err(protocol("expected a string list"));
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| protocol("expected string list items"))
        })
        .collect()
}

pub(crate) fn part_from_outcome(outcome: &FakeOutcome, index: usize) -> Result<Vec<u8>, RenderError> {
    outcome
        .parts
        .get(index)
        .cloned()
        .ok_or_else(|| protocol("missing binary part"))
}

fn value_part(
    value: &Value,
    parts: Vec<Vec<u8>>,
    index: usize,
) -> Result<Vec<u8>, RenderError> {
    let outcome = FakeOutcome {
        value: value.clone(),
        parts,
    };
    part_from_outcome(&outcome, index)
}

fn mime_from_value(value: &Value) -> Result<String, RenderError> {
    value
        .get("mimeType")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| protocol("expected a mimeType"))
}

pub(crate) fn page_check_from_value(value: &Value) -> Result<PageCheck, RenderError> {
    let ok = value
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or_else(|| protocol("check result without ok"))?;
    if !ok {
        let errors = value
            .get("errors")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        return Ok(PageCheck::Failed { errors });
    }
    let code = string_from_value(value.get("code").unwrap_or(&Value::Null))?;
    let abilities = value
        .get("abilities")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| match item.as_str() {
                    Some("ask") => Some(PageAbility::Ask),
                    Some("notify") => Some(PageAbility::Notify),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let warnings = value
        .get("warnings")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(PageCheck::Passed {
        code,
        abilities,
        warnings,
    })
}

pub(crate) fn page_picture_from_parts(
    value: &Value,
    parts: Vec<Vec<u8>>,
) -> Result<PagePicture, RenderError> {
    let bytes = value_part(value, parts, 0)?;
    let number = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| protocol(format!("picture {key}")))
    };
    Ok(PagePicture {
        bytes,
        mime_type: mime_from_value(value)?,
        hash: value
            .get("hash")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| protocol("picture hash"))?,
        width: number("width")?,
        height: number("height")?,
    })
}

pub(crate) fn page_picture_from_outcome(
    outcome: &FakeOutcome,
) -> Result<PagePicture, RenderError> {
    page_picture_from_parts(&outcome.value, outcome.parts.clone())
}

pub(crate) fn marked_picture_from_parts(
    value: &Value,
    parts: Vec<Vec<u8>>,
) -> Result<MarkedPicture, RenderError> {
    Ok(MarkedPicture {
        bytes: value_part(value, parts, 0)?,
        mime_type: mime_from_value(value)?,
    })
}

pub(crate) fn marked_picture_from_outcome(
    outcome: &FakeOutcome,
) -> Result<MarkedPicture, RenderError> {
    marked_picture_from_parts(&outcome.value, outcome.parts.clone())
}

pub(crate) fn model_picture_from_parts(
    value: &Value,
    parts: Vec<Vec<u8>>,
) -> Result<Option<ModelPicture>, RenderError> {
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(ModelPicture {
        bytes: value_part(value, parts, 0)?,
        mime_type: mime_from_value(value)?,
    }))
}

pub(crate) fn model_picture_from_outcome(
    outcome: &FakeOutcome,
) -> Result<Option<ModelPicture>, RenderError> {
    model_picture_from_parts(&outcome.value, outcome.parts.clone())
}

pub(crate) fn edited_picture_from_outcome(
    outcome: &FakeOutcome,
) -> Result<EditedPicture, RenderError> {
    Ok(EditedPicture {
        bytes: part_from_outcome(outcome, 0)?,
        mime_type: mime_from_value(&outcome.value)?,
    })
}

pub(crate) fn plot_from_parts(
    value: &Value,
    parts: Vec<Vec<u8>>,
) -> Result<PlotOutput, RenderError> {
    Ok(PlotOutput {
        svg: value
            .get("svg")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| protocol("plot svg"))?,
        png: value_part(value, parts, 0)?,
        spec: value.get("spec").cloned().unwrap_or(Value::Null),
        data: value
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    })
}

pub(crate) fn plot_from_outcome(outcome: &FakeOutcome) -> Result<PlotOutput, RenderError> {
    plot_from_parts(&outcome.value, outcome.parts.clone())
}

pub(crate) fn web_text_from_value(value: &Value) -> Result<WebText, RenderError> {
    Ok(WebText {
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        text: string_from_value(value.get("text").unwrap_or(&Value::Null))?,
    })
}

pub(crate) fn search_outcome_from_value(value: &Value) -> Result<SearchOutcome, RenderError> {
    if value.get("challenge").and_then(Value::as_bool) == Some(true) {
        return Ok(SearchOutcome::Challenge);
    }
    let Some(hits) = value.get("hits").and_then(Value::as_array) else {
        return Err(protocol("search hits"));
    };
    Ok(SearchOutcome::Hits(
        hits.iter()
            .map(|hit| SearchHit {
                title: hit.get("title").and_then(Value::as_str).unwrap_or_default().to_owned(),
                url: hit.get("url").and_then(Value::as_str).unwrap_or_default().to_owned(),
                snippet: hit
                    .get("snippet")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            })
            .collect(),
    ))
}

pub(crate) fn mail_text_from_value(value: &Value) -> Result<MailText, RenderError> {
    let field = |key: &str| string_from_value(value.get(key).unwrap_or(&Value::Null));
    Ok(MailText {
        original_text: field("originalText")?,
        text: field("text")?,
        filtered_text: field("filteredText")?,
    })
}

#[async_trait::async_trait]
impl crate::Render for HelperClient {
    async fn check_page(&self, source: &str) -> Result<PageCheck, RenderError> {
        let (value, _) = self
            .call("check_page", json!({ "source": source }), vec![], TIMEOUT_DEFAULT)
            .await?;
        page_check_from_value(&value)
    }

    async fn viewer_code(&self, source: &str) -> Result<String, RenderError> {
        let (value, _) = self
            .call("viewer_code", json!({ "source": source }), vec![], TIMEOUT_DEFAULT)
            .await?;
        string_from_value(&value)
    }

    async fn app_icon(&self, icon: &AppIcon) -> Result<Vec<u8>, RenderError> {
        let color = icon.color.map(|c| serde_json::to_value(c).unwrap_or(Value::Null));
        let args = json!({
            "id": icon.id,
            "icon": icon.icon,
            "color": color,
            "size": icon.size,
            "shape": match icon.shape { AppIconShape::Plate => "plate", AppIconShape::Full => "full" },
        });
        let (_, parts) = self.call("app_icon", args, vec![], TIMEOUT_DEFAULT).await?;
        parts.into_iter().next().ok_or_else(|| protocol("icon png"))
    }

    async fn page_picture(&self, bytes: &[u8]) -> Result<PagePicture, RenderError> {
        let (value, parts) = self
            .call("page_picture", json!({}), vec![bytes.to_vec()], TIMEOUT_DEFAULT)
            .await?;
        page_picture_from_parts(&value, parts)
    }

    async fn mark_up(&self, request: &MarkUpRequest<'_>) -> Result<MarkedPicture, RenderError> {
        let marks = serde_json::to_value(request.marks)
            .map_err(|err| protocol(err.to_string()))?;
        let (value, parts) = self
            .call(
                "mark_up",
                json!({ "marks": marks, "maxBytes": request.max_bytes }),
                vec![request.bytes.to_vec()],
                TIMEOUT_DEFAULT,
            )
            .await?;
        marked_picture_from_parts(&value, parts)
    }

    async fn model_picture(
        &self,
        bytes: &[u8],
        mime: &str,
    ) -> Result<Option<ModelPicture>, RenderError> {
        let (value, parts) = self
            .call(
                "model_picture",
                json!({ "mime": mime }),
                vec![bytes.to_vec()],
                TIMEOUT_DEFAULT,
            )
            .await?;
        model_picture_from_parts(&value, parts)
    }

    async fn edit_picture(&self, bytes: &[u8], mime: &str) -> Result<EditedPicture, RenderError> {
        let (value, parts) = self
            .call(
                "edit_picture",
                json!({ "mime": mime }),
                vec![bytes.to_vec()],
                TIMEOUT_DEFAULT,
            )
            .await?;
        Ok(EditedPicture {
            bytes: parts.into_iter().next().ok_or_else(|| protocol("edited png"))?,
            mime_type: mime_from_value(&value)?,
        })
    }

    async fn site_icon(&self, bytes: &[u8]) -> Result<Option<String>, RenderError> {
        let (value, _) = self
            .call("site_icon", json!({}), vec![bytes.to_vec()], TIMEOUT_WEB)
            .await?;
        Ok(value.as_str().map(str::to_owned))
    }

    async fn icon_links(&self, html: &str, page_url: &str) -> Result<Vec<String>, RenderError> {
        let (value, _) = self
            .call(
                "icon_links",
                json!({ "html": html, "pageUrl": page_url }),
                vec![],
                TIMEOUT_WEB,
            )
            .await?;
        string_list_from_value(&value)
    }

    async fn plot(
        &self,
        spec: &Value,
        data: Option<&[Value]>,
    ) -> Result<PlotOutput, RenderError> {
        let (value, parts) = self
            .call(
                "plot",
                json!({ "spec": spec, "data": data }),
                vec![],
                TIMEOUT_DEFAULT,
            )
            .await?;
        plot_from_parts(&value, parts)
    }

    async fn plot_catalog(&self, query: Option<&str>) -> Result<Value, RenderError> {
        let (value, _) = self
            .call("plot_catalog", json!({ "query": query }), vec![], TIMEOUT_DEFAULT)
            .await?;
        Ok(value)
    }

    async fn web_text(
        &self,
        bytes: &[u8],
        content_type: Option<&str>,
        url: &str,
    ) -> Result<WebText, RenderError> {
        let (value, _) = self
            .call(
                "web_text",
                json!({ "contentType": content_type, "url": url }),
                vec![bytes.to_vec()],
                TIMEOUT_WEB,
            )
            .await?;
        web_text_from_value(&value)
    }

    async fn decode_text(
        &self,
        bytes: &[u8],
        content_type: Option<&str>,
    ) -> Result<String, RenderError> {
        let (value, _) = self
            .call(
                "decode_text",
                json!({ "contentType": content_type }),
                vec![bytes.to_vec()],
                TIMEOUT_WEB,
            )
            .await?;
        string_from_value(&value)
    }

    async fn search_results(
        &self,
        bytes: &[u8],
        content_type: Option<&str>,
        max: usize,
    ) -> Result<SearchOutcome, RenderError> {
        let (value, _) = self
            .call(
                "search_results",
                json!({ "contentType": content_type, "max": max }),
                vec![bytes.to_vec()],
                TIMEOUT_WEB,
            )
            .await?;
        search_outcome_from_value(&value)
    }

    async fn registrable_domain(&self, host: &str) -> Result<Option<String>, RenderError> {
        let (value, _) = self
            .call(
                "registrable_domain",
                json!({ "host": host }),
                vec![],
                TIMEOUT_WEB,
            )
            .await?;
        Ok(value.as_str().map(str::to_owned))
    }

    async fn mail_text(&self, html: &str, omit_selector: &str) -> Result<MailText, RenderError> {
        let (value, _) = self
            .call(
                "mail_text",
                json!({ "html": html, "omitSelector": omit_selector }),
                vec![],
                TIMEOUT_MAIL,
            )
            .await?;
        mail_text_from_value(&value)
    }
}
