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

/// TS `EXTENSION_MIME_TYPES` (core `messages/attachments.ts`): the
/// type a file name's extension reports.
const EXTENSION_MIME_TYPES: &[(&str, &str)] = &[
    (".mp3", "audio/mpeg"),
    (".wav", "audio/wav"),
    (".ogg", "audio/ogg"),
    (".m4a", "audio/mp4"),
    (".mp4", "video/mp4"),
    (".mov", "video/quicktime"),
    (".3gp", "video/3gpp"),
    (".heic", "image/heic"),
    (".heif", "image/heif"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".png", "image/png"),
    (".webp", "image/webp"),
    (".gif", "image/gif"),
    (".pdf", "application/pdf"),
    (".epub", "application/epub+zip"),
    (".txt", "text/plain"),
    (".log", "text/plain"),
    (".md", "text/markdown"),
    (".markdown", "text/markdown"),
    (".csv", "text/csv"),
    (".xls", "application/vnd.ms-excel"),
    (
        ".xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        ".docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        ".pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    (".html", "text/html"),
    (".htm", "text/html"),
    (".json", "application/json"),
    (".zip", "application/zip"),
    (".rar", "application/vnd.rar"),
    (".7z", "application/x-7z-compressed"),
];

/// TS `MIME_TYPE_EXTENSIONS`: the extension each allowed type saves under.
const MIME_TYPE_EXTENSIONS: &[(&str, &str)] = &[
    ("audio/mpeg", ".mp3"),
    ("audio/wav", ".wav"),
    ("audio/ogg", ".ogg"),
    ("audio/mp4", ".m4a"),
    ("video/mp4", ".mp4"),
    ("video/quicktime", ".mov"),
    ("video/3gpp", ".3gp"),
    ("image/heic", ".heic"),
    ("image/heif", ".heif"),
    ("image/jpeg", ".jpg"),
    ("image/png", ".png"),
    ("image/webp", ".webp"),
    ("image/gif", ".gif"),
    ("application/pdf", ".pdf"),
    ("application/epub+zip", ".epub"),
    ("text/plain", ".txt"),
    ("text/markdown", ".md"),
    ("text/csv", ".csv"),
    ("application/vnd.ms-excel", ".xls"),
    (
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ".xlsx",
    ),
    (
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ".docx",
    ),
    (
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ".pptx",
    ),
    ("text/html", ".html"),
    ("application/json", ".json"),
    ("application/zip", ".zip"),
    ("application/vnd.rar", ".rar"),
    ("application/x-7z-compressed", ".7z"),
];

/// TS `inferAttachmentMimeType`: archive and audio aliases for a
/// reported type, the extension's type (Markdown and CSV win over
/// the types browsers misreport for them), then an allowed
/// reported type, then the extension's.
pub fn infer_attachment_mime_type(name: &str, reported_type: Option<&str>) -> Option<&'static str> {
    const ARCHIVE_ALIASES: &[(&str, &str)] = &[
        ("application/x-zip-compressed", "application/zip"),
        ("application/x-zip", "application/zip"),
        ("multipart/x-zip", "application/zip"),
        ("application/x-rar-compressed", "application/vnd.rar"),
        ("application/x-rar", "application/vnd.rar"),
        ("application/rar", "application/vnd.rar"),
        ("application/x-7z", "application/x-7z-compressed"),
    ];
    const AUDIO_ALIASES: &[(&str, &str)] = &[
        ("audio/mp3", "audio/mpeg"),
        ("audio/x-wav", "audio/wav"),
        ("audio/wave", "audio/wav"),
        ("audio/vnd.wave", "audio/wav"),
        ("audio/x-m4a", "audio/mp4"),
    ];
    if let Some(reported) = reported_type {
        if let Some((_, canonical)) = ARCHIVE_ALIASES.iter().find(|(alias, _)| *alias == reported) {
            return Some(canonical);
        }
        if let Some((_, canonical)) = AUDIO_ALIASES.iter().find(|(alias, _)| *alias == reported) {
            return Some(canonical);
        }
    }
    let extension_type = name.rfind('.').and_then(|dot| {
        let extension = name[dot..].to_lowercase();
        EXTENSION_MIME_TYPES
            .iter()
            .find(|(ext, _)| *ext == extension)
            .map(|(_, mime)| *mime)
    });
    if extension_type == Some("text/markdown")
        && reported_type.is_none_or(|reported| reported == "text/plain")
    {
        return extension_type;
    }
    if extension_type == Some("text/csv")
        && reported_type == Some("application/vnd.ms-excel")
    {
        return extension_type;
    }
    if let Some(reported) = reported_type
        && is_allowed_attachment_mime_type(reported)
        && let Some((mime, _)) = MIME_TYPE_EXTENSIONS.iter().find(|(mime, _)| *mime == reported)
    {
        return Some(mime);
    }
    extension_type
}

/// TS `attachmentExtensionForMimeType`.
pub fn attachment_extension_for_mime_type(mime_type: &str) -> &'static str {
    if !is_allowed_attachment_mime_type(mime_type) {
        return "";
    }
    MIME_TYPE_EXTENSIONS
        .iter()
        .find(|(mime, _)| *mime == mime_type)
        .map(|(_, ext)| *ext)
        .unwrap_or("")
}

/// TS `sliceWellFormed`: the first `max_units` UTF-16 units, with a
/// trailing half of a surrogate pair dropped rather than kept.
pub fn slice_well_formed(value: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut end = value.len();
    for (index, ch) in value.char_indices() {
        if units + ch.len_utf16() > max_units {
            end = index;
            break;
        }
        units += ch.len_utf16();
    }
    value[..end].to_owned()
}

const OFFICE_MIME_TYPES: [&str; 3] = [
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
];

/// TS `attachmentStoredName`: an Office file's stored name ends in
/// its type's own extension, whatever name it arrived with.
pub fn attachment_stored_name(name: &str, mime_type: &str) -> String {
    if !OFFICE_MIME_TYPES.contains(&mime_type) {
        return name.to_owned();
    }
    let extension = attachment_extension_for_mime_type(mime_type);
    if name.to_lowercase().ends_with(extension) {
        return name.to_owned();
    }
    let stem = match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    };
    let max_stem = ARTIFACT_NAME_MAX_LENGTH.saturating_sub(extension.len()).max(1);
    format!("{}{extension}", slice_well_formed(stem, max_stem))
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

    #[test]
    fn infer_and_stored_name_rules() {
        assert_eq!(infer_attachment_mime_type("a.PNG", None), Some("image/png"));
        assert_eq!(infer_attachment_mime_type("a.exe", None), None);
        assert_eq!(
            infer_attachment_mime_type("a.md", Some("text/plain")),
            Some("text/markdown")
        );
        assert_eq!(
            infer_attachment_mime_type("a.csv", Some("application/vnd.ms-excel")),
            Some("text/csv")
        );
        assert_eq!(
            infer_attachment_mime_type("a.bin", Some("application/x-zip")),
            Some("application/zip")
        );
        assert_eq!(
            infer_attachment_mime_type("a.bin", Some("audio/wave")),
            Some("audio/wav")
        );
        assert_eq!(
            infer_attachment_mime_type("a.bin", Some("application/pdf")),
            Some("application/pdf")
        );
        assert_eq!(
            attachment_stored_name(
                "Invoice.docm",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            ),
            "Invoice.docx"
        );
        assert_eq!(
            attachment_stored_name("notes.txt", "text/plain"),
            "notes.txt"
        );
        assert_eq!(slice_well_formed("ab🎉cd", 3), "ab");
        assert_eq!(slice_well_formed("ab🎉cd", 4), "ab🎉");
        assert_eq!(attachment_extension_for_mime_type("text/markdown"), ".md");
        assert_eq!(attachment_extension_for_mime_type("application/x-unknown"), "");
    }
}
