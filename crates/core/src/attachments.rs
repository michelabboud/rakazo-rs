//! Upload-side attachment rules (PAG-4): the MIME type an owned
//! upload is stored under, its stored name, base64 decoding with
//! the configured limit, and the limit itself from the
//! environment. TS source: `packages/core/src/messages/
//! attachments.ts` (`inferAttachmentMimeType`,
//! `decodeAttachmentBase64`, `uploadSizeFromEnv`) and
//! `apps/api/src/content/artifacts.ts`
//! (`resolveOwnedAttachmentMimeType`). Inference and stored names
//! already live in `rakazo-contracts`
//! (`threads_attachments`); this module delegates to them and adds
//! the upload-only rules.

use rakazo_contracts::threads_attachments::{
    ATTACHMENT_MAX_BYTES, attachment_size_label, attachment_stored_name,
    infer_attachment_mime_type, is_allowed_attachment_mime_type, is_attachment_archive_mime_type,
    is_attachment_audio_mime_type,
};

/// TS `inferAttachmentMimeType` (contracts port).
pub fn infer_mime(name: &str, reported_type: Option<&str>) -> Option<&'static str> {
    infer_attachment_mime_type(name, reported_type)
}

/// TS `attachmentStoredName` (contracts port).
pub fn stored_name(name: &str, mime_type: &str) -> String {
    attachment_stored_name(name, mime_type)
}

/// TS `resolveOwnedAttachmentMimeType`: an inferred archive or
/// audio type wins over the reported one; anything else keeps the
/// reported type, which must be an allowed attachment type.
pub fn upload_mime(name: &str, reported_type: &str) -> Result<String, String> {
    let inferred = infer_mime(name, Some(reported_type));
    let resolved = match inferred {
        Some(kind)
            if is_attachment_archive_mime_type(kind) || is_attachment_audio_mime_type(kind) =>
        {
            kind.to_owned()
        }
        _ => reported_type.to_owned(),
    };
    if !is_allowed_attachment_mime_type(&resolved) {
        return Err(format!("Unsupported attachment type: {resolved}"));
    }
    Ok(resolved)
}

/// TS `isWellFormedBase64`: trailing padding of 0-2 `=` only, and a
/// body of plain base64 characters (a flat scan, never a grouped
/// repetition, so multi-megabyte inputs cannot overflow a stack).
fn is_well_formed_base64(value: &str) -> bool {
    let padding = value
        .bytes()
        .rev()
        .take_while(|b| *b == b'=')
        .count()
        .min(2);
    let body = &value[..value.len() - padding];
    !body.contains('=')
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

fn base64_value(byte: u8) -> u32 {
    match byte {
        b'A'..=b'Z' => u32::from(byte - b'A'),
        b'a'..=b'z' => u32::from(byte - b'a') + 26,
        b'0'..=b'9' => u32::from(byte - b'0') + 52,
        b'+' => 62,
        _ => 63,
    }
}

/// Decode pre-validated standard base64 (length a multiple of 4,
/// padding only at the end).
fn decode_pvalidated(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for quad in bytes.chunks(4) {
        let pad = quad.iter().filter(|b| **b == b'=').count();
        let mut acc: u32 = 0;
        for (index, byte) in quad.iter().enumerate() {
            acc |= base64_value(*byte) << (18 - 6 * index);
        }
        out.push((acc >> 16) as u8);
        if pad < 2 {
            out.push((acc >> 8) as u8);
        }
        if pad < 1 {
            out.push(acc as u8);
        }
    }
    out
}

/// TS `decodeAttachmentBase64`: trim, refuse empty input, refuse
/// over the byte limit before decoding (the encoded length alone
/// decides), require well-formed base64, then re-check the decoded
/// length. Error texts are the TS `AttachmentValidationError`
/// messages.
pub fn decode_base64(content_base64: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let normalized = content_base64.trim();
    if normalized.is_empty() {
        return Err("Attachment content is empty".to_owned());
    }
    if normalized.len() > max_bytes.div_ceil(3) * 4 {
        return Err(format!(
            "Attachment exceeds the {} limit",
            attachment_size_label(max_bytes)
        ));
    }
    if !normalized.len().is_multiple_of(4) || !is_well_formed_base64(normalized) {
        return Err("Attachment content is not valid base64".to_owned());
    }
    let bytes = decode_pvalidated(normalized);
    if bytes.is_empty() {
        return Err("Attachment content is empty".to_owned());
    }
    if bytes.len() > max_bytes {
        return Err(format!(
            "Attachment exceeds the {} limit",
            attachment_size_label(max_bytes)
        ));
    }
    Ok(bytes)
}

/// TS `uploadSizeFromEnv`: `MAX_UPLOAD_SIZE_MB` in whole MiB, or
/// the default attachment limit when unset or blank. An invalid
/// value is an error naming the setting.
pub fn upload_limit_from_env(value: Option<&str>) -> Result<usize, String> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(ATTACHMENT_MAX_BYTES);
    };
    const RANGE_ERROR: &str =
        "MAX_UPLOAD_SIZE_MB must be a positive integer number of MiB within the safe byte range";
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RANGE_ERROR.to_owned());
    }
    let mb: u64 = value.parse().map_err(|_| RANGE_ERROR.to_owned())?;
    // Leave room for base64 expansion and the JSON envelope.
    const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
    if mb == 0 || mb > MAX_SAFE_INTEGER / (2 * 1024 * 1024) {
        return Err(RANGE_ERROR.to_owned());
    }
    Ok((mb * 1024 * 1024) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    // TS attachments.test.ts inference cases, through the delegate.
    #[test]
    fn infer_matches_typescript_cases() {
        for (extension, mime) in [
            ("xls", "application/vnd.ms-excel"),
            (
                "xlsx",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ),
            ("mp3", "audio/mpeg"),
            ("wav", "audio/wav"),
            ("ogg", "audio/ogg"),
            ("m4a", "audio/mp4"),
            ("mov", "video/quicktime"),
            ("3gp", "video/3gpp"),
            ("heic", "image/heic"),
            ("heif", "image/heif"),
        ] {
            for reported in [None, Some(""), Some(mime), Some("application/octet-stream")] {
                assert_eq!(
                    infer_mime(&format!("file.{extension}"), reported),
                    Some(mime)
                );
                assert_eq!(
                    infer_mime(&format!("FILE.{}", extension.to_uppercase()), reported),
                    Some(mime)
                );
            }
        }
        for (alias, expected) in [
            ("audio/mp3", "audio/mpeg"),
            ("audio/x-wav", "audio/wav"),
            ("audio/wave", "audio/wav"),
            ("audio/vnd.wave", "audio/wav"),
            ("audio/x-m4a", "audio/mp4"),
            ("application/x-zip", "application/zip"),
            ("application/x-rar", "application/vnd.rar"),
            ("application/x-7z", "application/x-7z-compressed"),
        ] {
            assert_eq!(infer_mime("clip", Some(alias)), Some(expected), "{alias}");
        }
        assert_eq!(infer_mime("clip.m4a", Some("audio/aac")), Some("audio/mp4"));
        assert_eq!(infer_mime("clip.aac", Some("audio/aac")), None);
        assert_eq!(infer_mime("clip.flac", Some("audio/flac")), None);
        for reported in ["__proto__", "constructor", "toString"] {
            assert_eq!(infer_mime("clip", Some(reported)), None, "{reported}");
        }
        assert_eq!(
            infer_mime("x.mov", Some("video/quicktime; codecs=avc1")),
            Some("video/quicktime")
        );
    }

    #[test]
    fn upload_mime_prefers_inferred_archive_and_audio_only() {
        assert_eq!(upload_mime("clip.mp3", "audio/mp3").unwrap(), "audio/mpeg");
        assert_eq!(
            upload_mime("a.zip", "application/x-zip").unwrap(),
            "application/zip"
        );
        // M3: inferred CSV loses to the reported Excel type.
        assert_eq!(
            upload_mime("data.csv", "application/vnd.ms-excel").unwrap(),
            "application/vnd.ms-excel"
        );
        // Inferred Markdown is neither archive nor audio, so the
        // reported type stands (TS resolveOwnedAttachmentMimeType).
        assert_eq!(upload_mime("notes.md", "text/plain").unwrap(), "text/plain");
        assert_eq!(
            upload_mime("x.exe", "application/x-msdownload").unwrap_err(),
            "Unsupported attachment type: application/x-msdownload"
        );
    }

    #[test]
    fn stored_name_rewrites_office_extensions() {
        let word = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
        assert_eq!(stored_name("Invoice.docm", word), "Invoice.docx");
        assert_eq!(stored_name("Invoice.docx", word), "Invoice.docx");
        assert_eq!(stored_name(".docx", word), ".docx");
        let long = format!("{}.docm", "a".repeat(255));
        let stored = stored_name(&long, word);
        assert_eq!(stored.chars().count(), 255);
        assert!(stored.ends_with(".docx"));
        assert_eq!(stored_name("photo.png", "image/png"), "photo.png");
    }

    fn encode(bytes: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk.len();
            let triple = u32::from(chunk[0]) << 16
                | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
                | u32::from(*chunk.get(2).unwrap_or(&0));
            out.push(ALPHABET[(triple >> 18) as usize & 63] as char);
            out.push(ALPHABET[(triple >> 12) as usize & 63] as char);
            out.push(if n > 1 {
                ALPHABET[(triple >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if n > 2 {
                ALPHABET[triple as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn decode_enforces_limits_before_and_after() {
        let limit = 1024 * 1024;
        for size in [limit, limit + 1, limit + 3] {
            let payload = encode(&vec![0u8; size]);
            if size == limit {
                assert_eq!(decode_base64(&payload, limit).unwrap().len(), limit);
            } else {
                assert_eq!(
                    decode_base64(&payload, limit).unwrap_err(),
                    "Attachment exceeds the 1 MiB limit"
                );
            }
        }
        let larger = encode(&vec![0u8; 11 * limit]);
        assert_eq!(
            decode_base64(&larger, 12 * limit).unwrap().len(),
            11 * limit
        );
        assert_eq!(
            decode_base64(&larger, ATTACHMENT_MAX_BYTES).unwrap_err(),
            "Attachment exceeds the 10 MiB limit"
        );
    }

    #[test]
    fn decode_rejects_malformed_and_empty() {
        assert_eq!(
            decode_base64("  ", 10).unwrap_err(),
            "Attachment content is empty"
        );
        assert_eq!(
            decode_base64("AB=C", 10).unwrap_err(),
            "Attachment content is not valid base64"
        );
        assert_eq!(
            decode_base64("abc", 10).unwrap_err(),
            "Attachment content is not valid base64"
        );
        assert_eq!(
            decode_base64("a bcd", 10).unwrap_err(),
            "Attachment content is not valid base64"
        );
        assert_eq!(decode_base64("aGVsbG8=", 10).unwrap(), b"hello");
        assert_eq!(decode_base64("  aGVsbG8=  ", 10).unwrap(), b"hello");
    }

    #[test]
    fn upload_limit_reads_whole_mib_only() {
        assert_eq!(upload_limit_from_env(None).unwrap(), ATTACHMENT_MAX_BYTES);
        assert_eq!(
            upload_limit_from_env(Some("  ")).unwrap(),
            ATTACHMENT_MAX_BYTES
        );
        assert_eq!(upload_limit_from_env(Some(" 5 ")).unwrap(), 5 * 1024 * 1024);
        for bad in ["0", "-1", "1.5", "abc", "99999999999999999999999"] {
            assert!(upload_limit_from_env(Some(bad)).is_err(), "{bad}");
        }
    }
}
