//! `read_file` (TOOL-16 T16-5/T16-6/T16-7): text in
//! line ranges, pictures for a model that sees them,
//! and the shell hint for what does not fit. A
//! stopped computer answers from its snapshot
//! without starting (T16-8). TS: `readFileFromTool`
//! in `workspace-file-tools.ts`, the picture rules
//! in `tool-result-image.ts`.

use std::sync::Arc;

use rakazo_adapters::computers::{SandboxError, SandboxProvider};
use rakazo_contracts::threads_attachments::infer_attachment_mime_type;
use serde_json::json;

use super::super::context::RunToolContext;
use super::super::reply::{ToolCall, ToolError, ToolImage, ToolReply};
use super::range::read_file_range;
use super::{
    TOOL_IMAGE_MAX_BYTES, arg_string, file_too_large_text, image_too_large_text, stored_scope,
};

/// The note a text-only model gets for a picture.
pub const IMAGE_MODEL_CANNOT_SEE: &str = "This is an image, and this bot's model cannot see images. Pick a vision-capable model to look at it.";
/// Bytes that start like a picture but do not decode.
pub const IMAGE_UNREADABLE: &str = "This image is corrupt or in a format that cannot be read.";

pub async fn read_file(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    let Some(computer) = &ctx.computer else {
        return Err(ToolError::Failed(super::NO_COMPUTER.to_owned()));
    };
    let file_path = arg_string(&call.args, "path", "");
    let scope = stored_scope(&ctx).await;
    let stored = scope
        .resolve(&file_path)
        .map_err(|error| ToolError::Failed(error.to_string()))?;
    let named_image =
        infer_attachment_mime_type(&file_path, None).is_some_and(|mime| mime.starts_with("image/"));
    let max_bytes = TOOL_IMAGE_MAX_BYTES as u64;
    let too_large = |limit: usize| {
        if named_image {
            image_too_large_text(&scope, &stored)
        } else {
            file_too_large_text(&scope, &stored, limit)
        }
    };
    let bytes = match super::stopped::read_stopped(&ctx, &stored, max_bytes).await {
        Some(Ok(bytes)) => bytes,
        Some(Err(SandboxError::FileTooLarge {
            max_bytes: stopped_max,
        })) => {
            let limit = stopped_max.min(max_bytes) as usize;
            return Ok(ToolReply::new(json!({
                "error": too_large(limit),
                "path": file_path,
            })));
        }
        _ => {
            let ready = computer.get("tool", &call.name).await?;
            let adapter = computer.adapter_ctx(&ready);
            match computer
                .sandbox()
                .read_file(&ready.reference, &stored, &adapter, Some(max_bytes))
                .await
            {
                Ok(bytes) => bytes,
                Err(SandboxError::FileTooLarge {
                    max_bytes: read_max,
                }) => {
                    let limit = read_max.min(max_bytes) as usize;
                    return Ok(ToolReply::new(json!({
                        "error": too_large(limit),
                        "path": file_path,
                    })));
                }
                Err(error) => return Err(ToolError::Failed(error.to_string())),
            }
        }
    };
    if bytes.len() as u64 > max_bytes {
        return Ok(ToolReply::new(json!({
            "error": too_large(TOOL_IMAGE_MAX_BYTES),
            "path": file_path,
            "size": bytes.len(),
        })));
    }
    if let Some(format) = rakazo_adapters::media::detect_image_mime(&bytes) {
        return image_result(&ctx, &bytes, format, &file_path).await;
    }
    let decoded = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            return Ok(ToolReply::new(json!({
                "error": "file is not UTF-8 text; use open_path to inspect it",
                "path": file_path,
            })));
        }
    };
    // Redact before any line is selected, so a secret
    // is never split across a chunk boundary.
    let redacted = ctx.redact(&decoded);
    Ok(ToolReply::new(read_file_range(
        &file_path,
        &redacted,
        call.args.get("offset"),
        call.args.get("limit"),
    )))
}

/// A picture comes back as image input when the
/// run's model can see, and as a short note when not
/// (TS `imageToolResult`): only the description is
/// stored; the pixels ride along for this call.
async fn image_result(
    ctx: &Arc<RunToolContext>,
    bytes: &[u8],
    format: &'static str,
    file_path: &str,
) -> Result<ToolReply, ToolError> {
    if !ctx.model_sees_images {
        return Ok(ToolReply::new(json!({
            "path": file_path,
            "mimeType": format,
            "error": IMAGE_MODEL_CANNOT_SEE,
        })));
    }
    let unreadable = move || {
        ToolReply::new(json!({
            "path": file_path,
            "mimeType": format,
            "error": IMAGE_UNREADABLE,
        }))
    };
    let Some((width, height)) = image_dimensions(bytes, format, true) else {
        return Ok(unreadable());
    };
    if width < 1 || height < 1 {
        return Ok(unreadable());
    }
    let picture = match ctx.deps.render.model_picture(bytes, format).await {
        Ok(Some(picture)) => picture,
        _ => return Ok(unreadable()),
    };
    let Some((sent_width, sent_height)) =
        image_dimensions(&picture.bytes, &picture.mime_type, false)
    else {
        return Ok(unreadable());
    };
    let mut described = json!({
        "path": file_path,
        "mimeType": format,
        "width": width,
        "height": height,
    });
    if sent_width != width || sent_height != height {
        described["scaledTo"] = json!(format!("{sent_width}x{sent_height}"));
    }
    let mut reply = ToolReply::new(described.clone());
    reply.stored = Some(described);
    reply.images = vec![ToolImage {
        mime_type: picture.mime_type,
        data: picture.bytes,
    }];
    Ok(reply)
}

/// Stored pixel dimensions from the format headers;
/// `oriented` applies a JPEG EXIF turn the way the
/// decoder's metadata reports it (the sent copy is
/// already turned, so it reads unswapped).
fn image_dimensions(bytes: &[u8], mime: &str, oriented: bool) -> Option<(u32, u32)> {
    let (mut width, mut height) = match mime {
        "image/png" => {
            let width = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
            let height = u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
            (width, height)
        }
        "image/gif" => {
            let width = u16::from_le_bytes(bytes.get(6..8)?.try_into().ok()?);
            let height = u16::from_le_bytes(bytes.get(8..10)?.try_into().ok()?);
            (width as u32, height as u32)
        }
        "image/jpeg" => jpeg_dimensions(bytes)?,
        "image/webp" => webp_dimensions(bytes)?,
        _ => return None,
    };
    if oriented
        && mime == "image/jpeg"
        && jpeg_exif_orientation(bytes).is_some_and(|turn| turn >= 5)
    {
        std::mem::swap(&mut width, &mut height);
    }
    Some((width, height))
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2usize; // past SOI
    while at + 4 <= bytes.len() {
        if bytes[at] != 0xff {
            return None;
        }
        let marker = bytes[at + 1];
        let length = u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]) as usize;
        if length < 2 {
            return None;
        }
        if matches!(marker, 0xc0..=0xc2) {
            let height = u16::from_be_bytes([*bytes.get(at + 5)?, *bytes.get(at + 6)?]) as u32;
            let width = u16::from_be_bytes([*bytes.get(at + 7)?, *bytes.get(at + 8)?]) as u32;
            return Some((width, height));
        }
        at += 2 + length;
    }
    None
}

fn jpeg_exif_orientation(bytes: &[u8]) -> Option<u16> {
    let mut at = 2usize;
    while at + 4 <= bytes.len() {
        if bytes[at] != 0xff {
            return None;
        }
        let marker = bytes[at + 1];
        let length = u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]) as usize;
        let segment = bytes.get(at + 4..at + 2 + length)?;
        if marker == 0xe1 && segment.starts_with(b"Exif\0\0") {
            let tiff = &segment[6..];
            let little = match tiff.get(0..2)? {
                b"II" => true,
                b"MM" => false,
                _ => return None,
            };
            let read16 = |at: usize| -> Option<u16> {
                let pair: [u8; 2] = tiff.get(at..at + 2)?.try_into().ok()?;
                Some(if little {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                })
            };
            let read32 = |at: usize| -> Option<u32> {
                let quad: [u8; 4] = tiff.get(at..at + 4)?.try_into().ok()?;
                Some(if little {
                    u32::from_le_bytes(quad)
                } else {
                    u32::from_be_bytes(quad)
                })
            };
            if read16(2)? != 42 {
                return None;
            }
            let ifd = read32(4)? as usize;
            let count = read16(ifd)? as usize;
            for index in 0..count {
                let entry = ifd + 2 + index * 12;
                if read16(entry)? == 0x0112 {
                    return read16(entry + 8);
                }
            }
            return None;
        }
        at += 2 + length;
    }
    None
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    match bytes.get(12..16)? {
        b"VP8X" => {
            let width =
                u32::from_le_bytes([*bytes.get(24)?, *bytes.get(25)?, *bytes.get(26)?, 0]) + 1;
            let height =
                u32::from_le_bytes([*bytes.get(27)?, *bytes.get(28)?, *bytes.get(29)?, 0]) + 1;
            Some((width, height))
        }
        b"VP8 " => {
            let width = u16::from_le_bytes([*bytes.get(26)?, *bytes.get(27)?]) & 0x3fff;
            let height = u16::from_le_bytes([*bytes.get(28)?, *bytes.get(29)?]) & 0x3fff;
            Some((width as u32, height as u32))
        }
        b"VP8L" => {
            let bits = bytes.get(21..25)?;
            let width = (bits[0] as u32) | (((bits[1] & 0x3f) as u32) << 8);
            let height = (((bits[1] >> 6) & 0x03) as u32)
                | ((bits[2] as u32) << 2)
                | (((bits[3] & 0x0f) as u32) << 10);
            Some((width + 1, height + 1))
        }
        _ => None,
    }
}
