//! Reading one raw inbound email (MSG-29): MIME parse
//! with mail-parser under postal-mime's limits, DKIM
//! through mail-auth, and the assembly of TS
//! `InboundEmail` — sender rules, keys, references,
//! automation flags, attachments. The API route depends
//! on this through its `InboundEmailReader` seam.

pub mod dkim;
pub mod text;

use std::collections::HashSet;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mail_auth::MessageAuthenticator;
use mail_parser::{Address, HeaderName, HeaderValue, Message, MessagePart, PartType};
use rakazo_core::inbound_email::{
    InboundEmail, InboundEmailAttachment, InboundSender, MAX_REFERENCES,
};

/// The message cannot be read (TS parse rejection); the
/// route answers it as its own unreadable error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadableEmail;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use dkim::{DkimOutcome, FromScan};
use text::inbound_email_body_text;

const MAX_PARTS: usize = 200;
const MAX_DEPTH: usize = 20;
const MAX_REFERENCES_KEPT: usize = 100;

/// Everything about one raw message the assembly needs
/// from the parse, before DKIM.
struct Parsed {
    message_id_raw: Option<String>,
    references_raw: String,
    in_reply_to_raw: String,
    subject: String,
    date: Option<String>,
    to: Vec<String>,
    cc: Vec<String>,
    plain: Option<String>,
    html: Option<String>,
    attachments: Vec<InboundEmailAttachment>,
}

/// The live reader: mail-parser plus mail-auth over
/// the system resolver.
pub struct LiveEmailReader {
    authenticator: MessageAuthenticator,
}

impl LiveEmailReader {
    pub fn new_system() -> Result<Self, String> {
        MessageAuthenticator::new_system_conf()
            .map(|authenticator| Self { authenticator })
            .map_err(|error| error.to_string())
    }

    pub async fn read(&self, raw: &[u8]) -> Result<InboundEmail, UnreadableEmail> {
        read(&self.authenticator, raw).await
    }
}

/// Read and check one raw message (TS `readInboundEmail`).
pub async fn read(
    authenticator: &MessageAuthenticator,
    raw: &[u8],
) -> Result<InboundEmail, UnreadableEmail> {
    let Some(message) = mail_parser::MessageParser::default().parse(raw) else {
        return read_garbage(raw);
    };
    if total_parts(&message) > MAX_PARTS || mime_depth(&message) > MAX_DEPTH {
        return Err(UnreadableEmail);
    }
    let parsed = parsed_parts(&message);
    let signature_fields = field_count(&message, "dkim-signature");
    let dkim = dkim::verify(authenticator, raw, &message, signature_fields).await;
    let scan = dkim::scan_from(&message, raw);
    Ok(assemble(&message, &parsed, &dkim, &scan))
}

/// postal-mime reads header-less garbage as a plain body;
/// mail-parser does too when it can, and this is the
/// fallback when it cannot.
fn read_garbage(raw: &[u8]) -> Result<InboundEmail, UnreadableEmail> {
    let text = String::from_utf8_lossy(raw).into_owned();
    let body = inbound_email_body_text(Some(&text), None);
    Ok(InboundEmail {
        key: fallback_key(None, None, &[], &[], "", Some(""), &body.key_text, &[]),
        text: body.text.clone(),
        whole_text: body.whole_text,
        model_text: body.model_text,
        ..Default::default()
    })
}

fn assemble(
    message: &Message<'_>,
    parsed: &Parsed,
    dkim: &DkimOutcome,
    scan: &FromScan,
) -> InboundEmail {
    let from_address: Option<String> = if dkim.checked
        && scan.from_fields == 1
        && scan.from_syntax_valid
        && scan.header_from.len() == 1
    {
        Some(scan.header_from[0].to_lowercase())
    } else {
        None
    };
    // Mail with too many signatures is never checked; its
    // sender is still shown, as unverified.
    let parsed_from = parsed_from(message);
    let sender: Option<String> = match (&from_address, dkim.checked) {
        (Some(address), _) => Some(address.clone()),
        (None, true) => None,
        (None, false) => parsed_from.as_ref().map(|(address, _)| address.clone()),
    };
    let single_fields = field_count(message, "to") <= 1
        && field_count(message, "cc") <= 1
        && field_count(message, "subject") <= 1;
    let from_domain = sender.as_ref().and_then(|address| {
        address
            .rsplit_once('@')
            .map(|(_, domain)| domain.to_owned())
    });

    let from_passes: Vec<&dkim::SignatureOutcome> = dkim
        .results
        .iter()
        .filter(|result| {
            result.pass
                && result.signing_domain.as_deref().map(str::to_lowercase)
                    == from_domain.as_deref().map(str::to_lowercase)
                && result.under_sized_zero
                && result.time_valid
        })
        .collect();
    let candidates: Vec<&&dkim::SignatureOutcome> = if from_address.is_none() || !single_fields {
        Vec::new()
    } else {
        from_passes
            .iter()
            .filter(|result| {
                // The owner's mail is taken as instructions,
                // subject included.
                result.signed_keys.iter().any(|k| k == "from")
                    && (field_count(message, "subject") == 0
                        || result.signed_keys.iter().any(|k| k == "subject"))
            })
            .collect()
    };
    let fully_signed = candidates.iter().find(|result| {
        (field_count(message, "to") == 0 || result.signed_keys.iter().any(|k| k == "to"))
            && (field_count(message, "cc") == 0 || result.signed_keys.iter().any(|k| k == "cc"))
    });
    let signature = fully_signed.copied();
    let sender_signature = fully_signed
        .copied()
        .or_else(|| candidates.first().copied());
    let unauthenticated_reason: Option<String> = if signature.is_some() {
        None
    } else if !dkim.checked {
        Some("too many signatures".to_owned())
    } else if from_address.is_none() {
        Some("no single valid From".to_owned())
    } else if !single_fields {
        Some("repeated To, Cc or Subject".to_owned())
    } else if from_passes.is_empty() {
        Some("no valid signature from the sender's domain".to_owned())
    } else {
        Some("signature leaves out required headers".to_owned())
    };

    // Every copy of a header counts, so an extra
    // "Auto-Submitted: no" cannot hide an auto-reply.
    let auto_submitted = values(message, "auto-submitted")
        .into_iter()
        .filter(|value| value != "no")
        .collect::<Vec<_>>();
    let automated = auto_submitted.iter().any(|value| value != "auto-generated")
        || values(message, "precedence")
            .iter()
            .any(|value| ["bulk", "junk", "list"].contains(&value.as_str()))
        || field_count(message, "list-id") > 0;

    let body = inbound_email_body_text(parsed.plain.as_deref(), parsed.html.as_deref());
    let from_name = match &sender {
        Some(sender)
            if parsed_from
                .as_ref()
                .is_some_and(|(address, _)| address == sender) =>
        {
            parsed_from
                .as_ref()
                .map(|(_, name)| name.clone())
                .unwrap_or_default()
        }
        _ => String::new(),
    };

    let (regular, inline): (Vec<_>, Vec<_>) =
        parsed.attachments.iter().partition(|file| !file.inline);
    let attachments: Vec<InboundEmailAttachment> = regular
        .iter()
        .chain(inline.iter())
        .map(|file| (*file).clone())
        .collect();

    let key = match sender_signature {
        Some(result) => format!("dkim:{}", result.id),
        None => fallback_key(
            parsed.message_id_raw.as_deref(),
            sender.as_deref(),
            &parsed.to,
            &parsed.cc,
            &parsed.subject,
            parsed.date.as_deref(),
            &body.key_text,
            &regular,
        ),
    };

    InboundEmail {
        key,
        from: sender.map(|address| InboundSender {
            address,
            name: from_name,
        }),
        message_id: message_ids(parsed.message_id_raw.as_deref().unwrap_or_default())
            .into_iter()
            .next(),
        references: {
            let mut seen = HashSet::new();
            let mut merged: Vec<String> = Vec::new();
            for id in message_ids(&parsed.references_raw)
                .into_iter()
                .chain(message_ids(&parsed.in_reply_to_raw))
            {
                if seen.insert(id.clone()) {
                    merged.push(id);
                }
            }
            merged.split_off(merged.len().saturating_sub(MAX_REFERENCES))
        },
        authenticated: signature.is_some(),
        sender_authenticated: sender_signature.is_some(),
        unauthenticated_reason,
        // Only the From domain's own signature decides;
        // another domain's slow DNS changes nothing.
        temporary_failure: signature.is_none()
            && from_domain.is_some()
            && dkim.results.iter().any(|result| {
                result.temperror
                    && result.signing_domain.as_deref().map(str::to_lowercase)
                        == from_domain.as_deref().map(str::to_lowercase)
            }),
        to: parsed.to.clone(),
        cc: parsed.cc.clone(),
        subject: parsed.subject.clone(),
        date: parsed
            .date
            .as_ref()
            .map(|date| date.chars().take(100).collect()),
        text: body.text.clone(),
        previous_text: (body.key_text != body.text).then(|| body.key_text.clone()),
        whole_text: body.whole_text.clone(),
        model_text: body.model_text.clone(),
        automated,
        auto_generated: !automated && !auto_submitted.is_empty(),
        attachments,
    }
}

#[allow(clippy::too_many_arguments)]
fn fallback_key(
    message_id: Option<&str>,
    sender: Option<&str>,
    to: &[String],
    cc: &[String],
    subject: &str,
    date: Option<&str>,
    key_text: &str,
    regular_attachments: &[&InboundEmailAttachment],
) -> String {
    let files: Vec<Value> = regular_attachments
        .iter()
        .map(|file| {
            json!([
                file.name,
                URL_SAFE_NO_PAD.encode(Sha256::digest(&file.bytes))
            ])
        })
        .collect();
    let payload = json!([
        message_id.unwrap_or_default(),
        sender,
        to,
        cc,
        subject,
        date.unwrap_or_default(),
        key_text,
        files,
    ]);
    format!(
        "sha256:{}",
        URL_SAFE_NO_PAD.encode(Sha256::digest(payload.to_string().as_bytes()))
    )
}

/// The `<id@host>` tokens of a field (TS `messageIds`).
fn message_ids(value: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let bytes = value.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            match value[i + 1..].find('>') {
                Some(rel) => {
                    let inner = &value[i + 1..i + 1 + rel];
                    if !inner.is_empty()
                        && inner.len() <= 250
                        && !inner
                            .bytes()
                            .any(|b| b == b'<' || b == b'>' || b.is_ascii_whitespace())
                    {
                        ids.push(value[i..=i + 1 + rel].to_owned());
                    }
                    i += rel + 2;
                    continue;
                }
                None => break,
            }
        }
        i += 1;
    }
    let skip = ids.len().saturating_sub(MAX_REFERENCES_KEPT);
    ids.split_off(skip)
}

fn field_count(message: &Message<'_>, name: &str) -> usize {
    message
        .headers()
        .iter()
        .filter(|header| header_name_matches(header, name))
        .count()
}

fn header_name_matches(header: &mail_parser::Header<'_>, name: &str) -> bool {
    match &header.name {
        HeaderName::Other(other) => other.eq_ignore_ascii_case(name),
        known => known.as_static_str().eq_ignore_ascii_case(name),
    }
}

/// Header values for the automation rules (TS `values`):
/// first `;` segment, trimmed, lowercased.
fn values(message: &Message<'_>, name: &str) -> Vec<String> {
    message
        .headers_raw()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| {
            dkim::unfold(value)
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_lowercase()
        })
        .collect()
}

fn first_raw_value(message: &Message<'_>, name: &str) -> Option<String> {
    message
        .headers_raw()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| dkim::unfold(value).trim().to_owned())
}

/// All mailbox addresses of a header, lowercased (TS
/// `addresses`): groups flattened, empties dropped.
fn addresses_of(message: &Message<'_>, name: HeaderName) -> Vec<String> {
    message
        .header_values(name)
        .filter_map(|value| value.as_address())
        .flat_map(|address| match address {
            Address::List(list) => list
                .iter()
                .map(|addr| {
                    (
                        addr.address
                            .as_ref()
                            .map(|a| a.as_ref().to_owned())
                            .unwrap_or_default(),
                        String::new(),
                    )
                })
                .collect::<Vec<_>>(),
            Address::Group(groups) => groups
                .iter()
                .flat_map(|group| {
                    group.addresses.iter().map(|addr| {
                        (
                            addr.address
                                .as_ref()
                                .map(|a| a.as_ref().to_owned())
                                .unwrap_or_default(),
                            String::new(),
                        )
                    })
                })
                .collect::<Vec<_>>(),
        })
        .map(|(address, _)| address.trim().to_lowercase())
        .filter(|address| !address.is_empty())
        .collect()
}

/// postal-mime's single parsed From (TS `parsedFrom`):
/// the first mailbox of the only From field, unless it is
/// a group.
fn parsed_from(message: &Message<'_>) -> Option<(String, String)> {
    if field_count(message, "from") != 1 {
        return None;
    }
    let address = message.from()?;
    match address {
        Address::List(list) => {
            let first = list.first()?;
            let addr = first
                .address
                .as_ref()
                .map(|a| a.trim().to_lowercase())
                .unwrap_or_default();
            if addr.is_empty() {
                return None;
            }
            let name = first
                .name
                .as_ref()
                .map(|n| n.trim().to_owned())
                .unwrap_or_default();
            Some((addr, name))
        }
        Address::Group(_) => None,
    }
}

fn parsed_parts(message: &Message<'_>) -> Parsed {
    let plain = message.body_text(0).map(|t| t.into_owned());
    let html = message.body_html(0).map(|t| t.into_owned());
    let mut attachments = Vec::new();
    for part in message.attachments() {
        let Some(file) = attachment_of(part, message.raw_message()) else {
            continue;
        };
        attachments.push(file);
    }
    Parsed {
        message_id_raw: first_raw_value(message, "message-id"),
        references_raw: first_raw_value(message, "references").unwrap_or_default(),
        in_reply_to_raw: first_raw_value(message, "in-reply-to").unwrap_or_default(),
        subject: message.subject().unwrap_or_default().trim().to_owned(),
        date: message.date().map(iso_date),
        to: addresses_of(message, HeaderName::To),
        cc: addresses_of(message, HeaderName::Cc),
        plain,
        html,
        attachments,
    }
}

/// postal-mime's lenient base64, decoded from the raw
/// encoded slice: characters outside the alphabet are
/// dropped, `=` padding is honoured by position, and a
/// trailing partial quantum of two or three characters
/// still yields its bytes (mail-parser's own decoder
/// disagrees on broken input).
fn lenient_base64(raw: &[u8]) -> Vec<u8> {
    use base64::Engine;
    let alphabet: Vec<u8> = raw
        .iter()
        .copied()
        .filter(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
        .collect();
    let mut out = Vec::new();
    let (quads, remainder) = alphabet.as_chunks::<4>();
    for chunk in quads {
        match base64::engine::general_purpose::STANDARD.decode(chunk) {
            Ok(bytes) => out.extend_from_slice(&bytes),
            Err(_) => break,
        }
    }
    if remainder.len() >= 2 {
        let mut padded = remainder.to_vec();
        while !padded.len().is_multiple_of(4) {
            padded.push(b'=');
        }
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&padded) {
            out.extend_from_slice(&bytes);
        }
    }
    out
}

fn attachment_of(part: &MessagePart<'_>, raw_message: &[u8]) -> Option<InboundEmailAttachment> {
    let (bytes, related) = match &part.body {
        PartType::Binary(bytes) => (bytes.as_ref().to_vec(), false),
        PartType::InlineBinary(bytes) => (bytes.as_ref().to_vec(), true),
        PartType::Text(text) => (text.as_bytes().to_vec(), false),
        PartType::Html(text) => (text.as_bytes().to_vec(), false),
        PartType::Multipart(_) | PartType::Message(_) => return None,
    };
    // postal-mime decodes by the Content-Transfer-Encoding
    // header itself, leniently; when it says base64, decode
    // the raw slice that way (mail-parser marks broken
    // parts with no encoding at all).
    let transfer_encoding = part
        .headers
        .iter()
        .find(|header| matches!(header.name, HeaderName::ContentTransferEncoding))
        .and_then(|header| match &header.value {
            HeaderValue::Text(text) => Some(text.trim().to_ascii_lowercase()),
            _ => None,
        });
    let bytes = if transfer_encoding.as_deref() == Some("base64") {
        let start = part.offset_body as usize;
        let end = (part.offset_end as usize).min(raw_message.len());
        if start <= end {
            lenient_base64(&raw_message[start..end])
        } else {
            bytes
        }
    } else {
        bytes
    };
    let content_type = part_content_type(part, HeaderName::ContentType);
    let mime_type = content_type
        .as_ref()
        .map(|(main, sub)| {
            if sub.is_empty() {
                main.to_lowercase()
            } else {
                format!("{main}/{sub}").to_lowercase()
            }
        })
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    let disposition = part_content_type(part, HeaderName::ContentDisposition)
        .map(|(main, _)| main.to_lowercase());
    let name = part_attribute(part, HeaderName::ContentDisposition, "filename")
        .or_else(|| part_attribute(part, HeaderName::ContentType, "name"))
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "attachment".to_owned());
    let inline =
        related || (disposition.as_deref() == Some("inline") && mime_type.starts_with("image/"));
    Some(InboundEmailAttachment {
        name,
        mime_type,
        bytes,
        inline,
    })
}

fn part_content_type(part: &MessagePart<'_>, name: HeaderName) -> Option<(String, String)> {
    let header = part.headers.iter().find(|h| h.name == name)?;
    match &header.value {
        HeaderValue::ContentType(content) => Some((
            content.c_type.to_string(),
            content
                .c_subtype
                .as_ref()
                .map(|s| s.to_string())
                .unwrap_or_default(),
        )),
        _ => None,
    }
}

fn part_attribute(part: &MessagePart<'_>, name: HeaderName, attribute: &str) -> Option<String> {
    let header = part.headers.iter().find(|h| h.name == name)?;
    match &header.value {
        HeaderValue::ContentType(content) => content.attributes.as_ref().and_then(|attrs| {
            attrs
                .iter()
                .find(|attr| attr.name.eq_ignore_ascii_case(attribute))
                .map(|attr| attr.value.to_string())
        }),
        _ => None,
    }
}

/// postal-mime's ISO date (`2024-01-01T10:00:00.000Z`).
fn iso_date(date: &mail_parser::DateTime) -> String {
    let offset_seconds = (i64::from(date.tz_hour) * 3600 + i64::from(date.tz_minute) * 60)
        * if date.tz_before_gmt { -1 } else { 1 };
    let local = days_from_civil(i64::from(date.year), date.month, date.day) * 86_400
        + i64::from(date.hour) * 3600
        + i64::from(date.minute) * 60
        + i64::from(date.second);
    let utc = local - offset_seconds;
    let (year, month, day) = civil_from_days(utc.div_euclid(86_400));
    let secs = utc.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u8, day: u8) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u8, u8) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Every MIME part, containers and nested messages
/// included (postal-mime `maxPartCount`).
fn total_parts(message: &Message<'_>) -> usize {
    fn nested(message: &Message<'_>) -> usize {
        message
            .parts
            .iter()
            .map(|part| match &part.body {
                PartType::Message(inner) => nested(inner),
                _ => 0,
            })
            .sum::<usize>()
            + message.parts.len()
    }
    nested(message)
}

/// Deepest multipart nesting (postal-mime
/// `maxNestingDepth`): root multipart is level 1.
fn mime_depth(message: &Message<'_>) -> usize {
    fn part_depth(message: &Message<'_>, id: u32) -> usize {
        let Some(part) = message.parts.get(id as usize) else {
            return 0;
        };
        match &part.body {
            PartType::Multipart(children) => {
                1 + children
                    .iter()
                    .map(|child| part_depth(message, *child))
                    .max()
                    .unwrap_or(0)
            }
            PartType::Message(inner) => 1 + mime_depth(inner),
            _ => 0,
        }
    }
    part_depth(message, 0)
}
