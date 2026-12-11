//! TS source: ~/projects/rakazo/packages/contracts/src/threads/attachments.ts
//! Ported constants and MIME helpers; JSON values identical to TS.

/// Default for deployments and clients connected to older servers.
pub const ATTACHMENT_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const ATTACHMENT_MAX_COUNT: usize = 4;
/// Hard ceiling for the configurable per-message limit.
pub const ATTACHMENT_COUNT_CEILING: usize = 100;
/// Shared photo preparation policy for web and mobile composers.
pub const ATTACHMENT_IMAGE_MAX_EDGE: usize = 1_600;
pub const ATTACHMENT_IMAGE_QUALITY: f64 = 0.7;
pub const ARTIFACT_NAME_MAX_LENGTH: usize = 255;
pub const ARTIFACT_DESCRIPTION_MAX_LENGTH: usize = 280;
/// Base64 expands payload by 4/3; cap before decode to reject oversize uploads cheaply.
pub const ATTACHMENT_MAX_BASE64_LENGTH: usize = ATTACHMENT_MAX_BYTES.div_ceil(3) * 4;

pub const ATTACHMENT_IMAGE_MIME_TYPES: [&str; 4] =
    ["image/jpeg", "image/png", "image/webp", "image/gif"];

const STEP_SCREENSHOT_PROFILE: &str = ";profile=step-screenshot";

/// TS `stepScreenshotMimeType`.
pub fn step_screenshot_mime_type(image_type: &str) -> String {
    format!("{image_type}{STEP_SCREENSHOT_PROFILE}")
}

/// TS `isStepScreenshotMimeType`.
pub fn is_step_screenshot_mime_type(mime_type: &str) -> bool {
    mime_type.ends_with(STEP_SCREENSHOT_PROFILE)
}

/// The image type a kept screenshot, or an image attachment, shows as; else None.
pub fn stored_image_mime_type(mime_type: &str) -> Option<String> {
    let base = mime_type
        .strip_suffix(STEP_SCREENSHOT_PROFILE)
        .unwrap_or(mime_type);
    if ATTACHMENT_IMAGE_MIME_TYPES.contains(&base) {
        Some(base.to_string())
    } else {
        None
    }
}

pub const ATTACHMENT_AUDIO_MIME_TYPES: [&str; 4] =
    ["audio/mpeg", "audio/wav", "audio/ogg", "audio/mp4"];

pub const ATTACHMENT_ARCHIVE_MIME_TYPES: [&str; 3] = [
    "application/zip",
    "application/vnd.rar",
    "application/x-7z-compressed",
];

/// TS `ATTACHMENT_FILE_MIME_TYPES` (audio, documents and media, archives last).
pub const ATTACHMENT_FILE_MIME_TYPES: [&str; 23] = [
    "audio/mpeg",
    "audio/wav",
    "audio/ogg",
    "audio/mp4",
    "video/mp4",
    "video/quicktime",
    "video/3gpp",
    "image/heic",
    "image/heif",
    "application/pdf",
    // EPUB books. Stored and downloaded as files; no chat preview.
    "application/epub+zip",
    "text/plain",
    "text/markdown",
    "text/csv",
    "application/vnd.ms-excel",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "text/html",
    "application/json",
    "application/zip",
    "application/vnd.rar",
    "application/x-7z-compressed",
];

/// TS `ATTACHMENT_ALLOWED_MIME_TYPES` (images first, then files).
pub const ATTACHMENT_ALLOWED_MIME_TYPES: [&str; 27] = [
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/gif",
    "audio/mpeg",
    "audio/wav",
    "audio/ogg",
    "audio/mp4",
    "video/mp4",
    "video/quicktime",
    "video/3gpp",
    "image/heic",
    "image/heif",
    "application/pdf",
    "application/epub+zip",
    "text/plain",
    "text/markdown",
    "text/csv",
    "application/vnd.ms-excel",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "text/html",
    "application/json",
    "application/zip",
    "application/vnd.rar",
    "application/x-7z-compressed",
];

/// TS `isAttachmentImageMimeType`.
pub fn is_attachment_image_mime_type(mime_type: &str) -> bool {
    ATTACHMENT_IMAGE_MIME_TYPES.contains(&mime_type)
}

/// How every client previews a saved file (TS `ArtifactPreviewKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactPreviewKind {
    Html,
    Markdown,
    Pdf,
    Image,
    Video,
    Text,
    None,
}

const TEXT_APPLICATION_MIME_TYPES: [&str; 7] = [
    "application/json",
    "application/xml",
    "application/yaml",
    "application/x-yaml",
    "application/javascript",
    "application/x-sh",
    "application/sql",
];

/// TS `artifactPreviewKind`.
pub fn artifact_preview_kind(mime_type: &str) -> ArtifactPreviewKind {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    match base.as_str() {
        "text/html" => ArtifactPreviewKind::Html,
        "text/markdown" => ArtifactPreviewKind::Markdown,
        "application/pdf" => ArtifactPreviewKind::Pdf,
        "video/mp4" => ArtifactPreviewKind::Video,
        _ if is_attachment_image_mime_type(&base) => ArtifactPreviewKind::Image,
        _ if base.starts_with("text/") || TEXT_APPLICATION_MIME_TYPES.contains(&base.as_str()) => {
            ArtifactPreviewKind::Text
        }
        _ => ArtifactPreviewKind::None,
    }
}

/// TS `isAttachmentAudioMimeType`.
pub fn is_attachment_audio_mime_type(mime_type: &str) -> bool {
    ATTACHMENT_AUDIO_MIME_TYPES.contains(&mime_type)
}

/// TS `isAttachmentArchiveMimeType`.
pub fn is_attachment_archive_mime_type(mime_type: &str) -> bool {
    ATTACHMENT_ARCHIVE_MIME_TYPES.contains(&mime_type)
}

/// TS `isAllowedAttachmentMimeType`.
pub fn is_allowed_attachment_mime_type(mime_type: &str) -> bool {
    ATTACHMENT_ALLOWED_MIME_TYPES.contains(&mime_type)
}

/// Effective per-file upload limit advertised in me/bootstrap.
pub fn attachment_max_bytes(max_upload_size_bytes: Option<usize>) -> usize {
    max_upload_size_bytes.unwrap_or(ATTACHMENT_MAX_BYTES)
}

/// TS `attachmentSizeLabel` ("10 MiB").
pub fn attachment_size_label(max_bytes: usize) -> String {
    let mib = max_bytes as f64 / (1024.0 * 1024.0);
    if mib.fract() == 0.0 {
        format!("{} MiB", mib as i64)
    } else {
        format!("{mib} MiB")
    }
}

/// Effective per-message limit, including the fallback for older servers.
pub fn attachment_max_count(max_attachments_per_message: Option<usize>) -> usize {
    max_attachments_per_message.unwrap_or(ATTACHMENT_MAX_COUNT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_lists_and_preview_kinds() {
        assert_eq!(ATTACHMENT_ALLOWED_MIME_TYPES.len(), 27);
        assert_eq!(ATTACHMENT_FILE_MIME_TYPES.len(), 23);
        assert_eq!(
            artifact_preview_kind("text/html; charset=utf-8"),
            ArtifactPreviewKind::Html
        );
        assert_eq!(
            artifact_preview_kind("application/pdf"),
            ArtifactPreviewKind::Pdf
        );
        assert_eq!(
            artifact_preview_kind("image/png"),
            ArtifactPreviewKind::Image
        );
        assert_eq!(
            artifact_preview_kind("application/json"),
            ArtifactPreviewKind::Text
        );
        assert_eq!(
            artifact_preview_kind("application/x-unknown"),
            ArtifactPreviewKind::None
        );
        assert_eq!(attachment_size_label(10 * 1024 * 1024), "10 MiB");
        assert_eq!(
            stored_image_mime_type("image/webp;profile=step-screenshot"),
            Some("image/webp".to_string())
        );
        assert!(is_step_screenshot_mime_type(&step_screenshot_mime_type(
            "image/png"
        )));
    }
}
