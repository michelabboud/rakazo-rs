//! One image from an Images-API-style endpoint (PAG-15 A1):
//! a JSON POST answered with `data[0]` inline base64 or as a
//! link, which is downloaded like any untrusted output URL.

use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use rakazo_contracts::threads_attachments::{
    ATTACHMENT_MAX_BASE64_LENGTH, ATTACHMENT_MAX_BYTES,
};
use serde_json::{Value, json};

use super::{
    GENERATED_IMAGE_MIME_TYPES, MediaError, MediaHttpRequest, MediaSignal, MediaTransport,
    Output, SourceImage, detect_image_mime, map_transport_error, media_http_error,
    validate_generated, validate_prompt,
};

const IMAGE_TIMEOUT: Duration = Duration::from_secs(180);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: usize =
    ATTACHMENT_MAX_BASE64_LENGTH * 17 / 16 + 64 * 1024 + 1;

/// The usage an Images API response reported (lenient: a usage
/// that does not parse counts as none, TS `.catch(undefined)`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImagesApiUsage {
    pub cost: Option<f64>,
    pub input_tokens: Option<i64>,
    pub image_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
}

fn parse_usage(value: &Value) -> Option<ImagesApiUsage> {
    let object = value.as_object()?;
    let nonnegative_number = |key: &str| -> Option<Option<f64>> {
        match object.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(Value::Number(n)) => n.as_f64().filter(|v| *v >= 0.0).map(Some),
            Some(_) => None,
        }
    };
    let nonnegative_int = |slot: &Value, key: &str| -> Option<Option<i64>> {
        match slot.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(Value::Number(n)) => n.as_i64().filter(|v| *v >= 0).map(Some),
            Some(_) => None,
        }
    };
    let usage = ImagesApiUsage {
        cost: nonnegative_number("cost")?,
        input_tokens: nonnegative_int(value, "input_tokens")?,
        image_tokens: match object.get("input_tokens_details") {
            None | Some(Value::Null) => None,
            Some(details) => nonnegative_int(details, "image_tokens")?,
        },
        output_tokens: nonnegative_int(value, "output_tokens")?,
    };
    Some(usage)
}

/// A2: media model ids are 1–200 of letters, digits and
/// `_ . : / @ + -`.
pub fn is_media_model_id(model: &str) -> bool {
    !model.is_empty()
        && model.chars().count() <= 200
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '@' | '+' | '-'))
}

pub fn check_media_model_id(model: &str) -> Result<(), String> {
    if is_media_model_id(model) {
        Ok(())
    } else {
        Err("Invalid media model id".to_owned())
    }
}

/// A picture to edit as the data URL Images API endpoints take.
pub fn image_data_url(image: &SourceImage) -> String {
    format!(
        "data:{};base64,{}",
        image.mime_type,
        STANDARD.encode(&image.bytes)
    )
}

/// The cost a response's usage implies, when it can be priced
/// that way (each service supplies its own rule).
pub type ImagesCostFn<'a> = &'a (dyn Fn(&ImagesApiUsage) -> Option<i64> + Send + Sync);

pub struct ImagesApiRequest<'a> {
    pub endpoint: String,
    pub api_key: &'a str,
    pub model: &'a str,
    pub prompt: &'a str,
    /// Extra request fields (routing, input references, edits).
    pub extra_body: Option<Value>,
    pub cost_micros: Option<ImagesCostFn<'a>>,
}

fn decode_image(raw: &str) -> Result<Vec<u8>, MediaError> {
    let encoded: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if encoded.len() > ATTACHMENT_MAX_BASE64_LENGTH {
        return Err(MediaError::Code("output_limit"));
    }
    let padding = encoded.bytes().rev().take_while(|b| *b == b'=').count();
    let body = &encoded[..encoded.len() - padding.min(encoded.len())];
    if encoded.is_empty()
        || !encoded.len().is_multiple_of(4)
        || padding > 2
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return Err(MediaError::provider_failure());
    }
    STANDARD
        .decode(&encoded)
        .map_err(|_| MediaError::provider_failure())
}

async fn download(
    transport: &dyn MediaTransport,
    url: &str,
    signal: &MediaSignal,
) -> Result<Vec<u8>, MediaError> {
    let response = transport
        .fetch_output(url, DOWNLOAD_TIMEOUT, ATTACHMENT_MAX_BYTES, signal)
        .await
        .map_err(|err| map_transport_error(err, signal))?;
    if !(200..300).contains(&response.status) {
        return Err(MediaError::provider_failure());
    }
    Ok(response.body)
}

/// One Images API image (A1). The format is read from the
/// bytes; a wrong-shaped usage yields no cost.
pub async fn request_images_api_image(
    transport: &dyn MediaTransport,
    request: &ImagesApiRequest<'_>,
    signal: &MediaSignal,
) -> Result<Output, MediaError> {
    let prompt = validate_prompt(request.prompt)?;
    signal.check()?;
    let mut body = match &request.extra_body {
        Some(Value::Object(extra)) => extra.clone(),
        _ => serde_json::Map::new(),
    };
    body.insert("model".to_owned(), json!(request.model));
    body.insert("prompt".to_owned(), json!(prompt));
    body.insert("n".to_owned(), json!(1));
    let response = transport
        .send(
            MediaHttpRequest {
                method: "POST",
                url: request.endpoint.clone(),
                headers: vec![
                    (
                        "Authorization".to_owned(),
                        format!("Bearer {}", request.api_key),
                    ),
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                ],
                body: Some(serde_json::to_vec(&Value::Object(body)).expect("request body")),
            },
            IMAGE_TIMEOUT,
            MAX_RESPONSE_BYTES,
            signal,
        )
        .await
        .map_err(|err| map_transport_error(err, signal))?;
    if !(200..300).contains(&response.status) {
        return Err(media_http_error(response.status));
    }
    let parsed: Value = serde_json::from_slice(&response.body)
        .map_err(|_| MediaError::provider_failure())?;
    let Some(item) = parsed
        .get("data")
        .and_then(Value::as_array)
        .and_then(|data| data.first())
    else {
        return Err(MediaError::provider_failure());
    };
    let bytes = if let Some(encoded) = item.get("b64_json").and_then(Value::as_str) {
        if encoded.is_empty() {
            return Err(MediaError::provider_failure());
        }
        decode_image(encoded)?
    } else if let Some(url) = item.get("url").and_then(Value::as_str) {
        if url.is_empty() {
            return Err(MediaError::provider_failure());
        }
        download(transport, url, signal).await?
    } else {
        return Err(MediaError::provider_failure());
    };
    let mime = detect_image_mime(&bytes)
        .filter(|mime| GENERATED_IMAGE_MIME_TYPES.contains(mime))
        .ok_or_else(MediaError::provider_failure)?;
    validate_generated(bytes.len(), mime, false)?;
    let cost_micros = parsed
        .get("usage")
        .and_then(parse_usage)
        .and_then(|usage| request.cost_micros.and_then(|cost| cost(&usage)));
    Ok(Output {
        bytes,
        mime,
        cost_micros,
    })
}
