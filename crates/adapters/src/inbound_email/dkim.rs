//! DKIM checking (MSG-29): mailauth's result semantics
//! (TS `dkimVerify`) over the raw message, with the
//! From-field scan mailauth does itself (`fromFields`,
//! `headerFrom`, `fromSyntax`) so the sender rules read
//! the same facts. Verification DNS goes through the
//! injected authenticator (system resolver in the app,
//! a loopback fake in tests) with a hard time limit.

use std::time::Duration;

use mail_auth::MessageAuthenticator;
use mail_auth::dkim::{Canonicalization, DkimResult, Signature};
use mail_parser::{Address, HeaderName, Message};
use sha2::{Digest, Sha256};

/// One signature's checked facts (TS mailauth results).
#[derive(Clone, Debug)]
pub struct SignatureOutcome {
    pub pass: bool,
    pub temperror: bool,
    pub signing_domain: Option<String>,
    pub signed_keys: Vec<String>,
    pub id: String,
    pub under_sized_zero: bool,
    pub time_valid: bool,
}

/// The From-field scan (TS mailauth `headerFrom`,
/// `fromFields`, `fromSyntax`).
#[derive(Clone, Debug, Default)]
pub struct FromScan {
    pub from_fields: usize,
    pub from_syntax_valid: bool,
    pub header_from: Vec<String>,
}

/// The check outcome; `checked` is false only when the
/// message carried too many signatures to verify (TS
/// `dkim === null`), which keeps the parsed sender.
#[derive(Clone, Debug, Default)]
pub struct DkimOutcome {
    pub checked: bool,
    pub results: Vec<SignatureOutcome>,
}

const MAX_SIGNATURES: usize = 5;
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// mailauth's signature id: the SHA-256 hex of the decoded
/// `b=` value (TS `id` on each result).
pub fn signature_id(signature: &[u8]) -> String {
    let digest = Sha256::digest(signature);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn time_valid(signature: &Signature, now: u64) -> bool {
    // mailauth `getSignatureTimeValid`: t in the future or
    // x in the past makes the signature time-invalid.
    if signature.t != 0 && signature.t > now {
        return false;
    }
    if signature.x != 0 && signature.x < now {
        return false;
    }
    true
}

/// Canonicalized body length for the `l=` rule (TS
/// `underSized`): the full canonicalized body must fit
/// inside the signed byte count.
fn canonical_body_len(body: &[u8], relaxed: bool) -> usize {
    let text = String::from_utf8_lossy(body);
    let mut lines: Vec<String> = Vec::new();
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if relaxed {
            // Compress whitespace runs, then trim the end.
            let mut squashed = String::with_capacity(line.len());
            let mut whitespace = false;
            for ch in line.chars() {
                if ch == ' ' || ch == '\t' {
                    if !whitespace {
                        squashed.push(' ');
                    }
                    whitespace = true;
                } else {
                    whitespace = false;
                    squashed.push(ch);
                }
            }
            lines.push(squashed.trim_end().to_owned());
        } else {
            lines.push(line.to_owned());
        }
    }
    if text.is_empty() {
        return 0;
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return 0;
    }
    // Lines joined with CRLF plus a final CRLF.
    lines.iter().map(|line| line.len() + 2).sum()
}

fn body_of(raw: &[u8]) -> &[u8] {
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i..].starts_with(b"\r\n\r\n") {
            return &raw[i + 4..];
        }
        if raw[i..].starts_with(b"\n\n") {
            return &raw[i + 2..];
        }
        if raw[i..].starts_with(b"\r\n\n") {
            return &raw[i + 3..];
        }
        if raw[i..].starts_with(b"\n\r\n") {
            return &raw[i + 3..];
        }
        i += 1;
    }
    &[]
}

fn outcome_of(
    signature: &Signature,
    raw: &[u8],
    now: u64,
    pass: bool,
    temperror: bool,
) -> SignatureOutcome {
    let relaxed_body = signature.cb == Canonicalization::Relaxed;
    let under_sized_zero =
        signature.l == 0 || canonical_body_len(body_of(raw), relaxed_body) as u64 <= signature.l;
    SignatureOutcome {
        pass,
        temperror,
        signing_domain: Some(signature.d.clone()),
        signed_keys: signature.h.iter().map(|h| h.to_ascii_lowercase()).collect(),
        id: signature_id(&signature.b),
        under_sized_zero,
        time_valid: time_valid(signature, now),
    }
}

/// Check the message's signatures (TS `dkimVerify`):
/// at most five, DNS through the authenticator, ten
/// seconds at most.
pub async fn verify(
    authenticator: &MessageAuthenticator,
    raw: &[u8],
    parsed: &Message<'_>,
    signature_fields: usize,
) -> DkimOutcome {
    if signature_fields > MAX_SIGNATURES {
        return DkimOutcome::default();
    }
    let now = now_epoch();
    let Some(authenticated) = mail_auth::AuthenticatedMessage::parse(raw) else {
        // Cannot happen for a parsed message; treat every
        // signature as a temporary failure rather than
        // trusting the sender.
        return synthetic_temperror(parsed, raw, now);
    };
    let attempt = authenticator.verify_dkim(&authenticated);
    match tokio::time::timeout(VERIFY_TIMEOUT, attempt).await {
        Ok(outputs) => {
            let results = outputs
                .into_iter()
                .filter_map(|output| {
                    let signature = output.signature()?;
                    let pass = matches!(output.result(), DkimResult::Pass);
                    let temperror = matches!(output.result(), DkimResult::TempError(_));
                    Some(outcome_of(signature, raw, now, pass, temperror))
                })
                .collect();
            DkimOutcome {
                checked: true,
                results,
            }
        }
        Err(_) => synthetic_temperror(parsed, raw, now),
    }
}

/// Every parsed signature as a temporary failure (the
/// timeout and unparseable-message paths).
fn synthetic_temperror(parsed: &Message<'_>, raw: &[u8], now: u64) -> DkimOutcome {
    let signatures: Vec<SignatureOutcome> = parsed
        .headers()
        .iter()
        .filter(|header| matches!(header.name, HeaderName::DkimSignature))
        .filter_map(|header| {
            let text = match &header.value {
                mail_parser::HeaderValue::Text(text) => text.as_ref(),
                _ => return None,
            };
            let signature = Signature::parse(text.as_bytes()).ok()?;
            Some(outcome_of(&signature, raw, now, false, true))
        })
        .collect();
    DkimOutcome {
        checked: true,
        results: signatures,
    }
}

/// All mailboxes of one address header, groups flattened
/// (TS mailauth `headerFrom` and postal `addresses`).
fn mailboxes(address: &Address<'_>) -> Vec<(String, String)> {
    match address {
        Address::List(list) => list
            .iter()
            .map(|addr| {
                (
                    addr.address
                        .as_ref()
                        .map(|a| a.as_ref().to_owned())
                        .unwrap_or_default(),
                    addr.name
                        .as_ref()
                        .map(|n| n.as_ref().to_owned())
                        .unwrap_or_default(),
                )
            })
            .collect(),
        Address::Group(groups) => groups
            .iter()
            .flat_map(|group| {
                group.addresses.iter().map(|addr| {
                    (
                        addr.address
                            .as_ref()
                            .map(|a| a.as_ref().to_owned())
                            .unwrap_or_default(),
                        addr.name
                            .as_ref()
                            .map(|n| n.as_ref().to_owned())
                            .unwrap_or_default(),
                    )
                })
            })
            .collect(),
    }
}

/// Every mailbox address of every field with this name,
/// in order, groups flattened.
pub fn field_mailboxes(message: &Message<'_>, name: HeaderName) -> Vec<(String, String)> {
    message
        .header_values(name)
        .filter_map(|value| value.as_address())
        .flat_map(mailboxes)
        .collect()
}

/// The From-field scan mailauth makes (count, strict
/// syntax, every address).
pub fn scan_from(message: &Message<'_>, raw: &[u8]) -> FromScan {
    let mut scan = FromScan {
        from_fields: 0,
        from_syntax_valid: true,
        header_from: Vec::new(),
    };
    for (name, value) in message.headers_raw() {
        if !name.eq_ignore_ascii_case("from") {
            continue;
        }
        scan.from_fields += 1;
        let unfolded = unfold(value);
        if !strict_from_valid(&unfolded) {
            scan.from_syntax_valid = false;
        }
        let _ = raw;
    }
    for value in message.header_values(HeaderName::From) {
        if let Some(address) = value.as_address() {
            for (addr, _) in mailboxes(address) {
                if !addr.is_empty() {
                    scan.header_from.push(addr);
                }
            }
        }
    }
    scan
}

/// Unfold a raw header value: folding CRLF removed.
/// (Bodies never reach here.)
pub(crate) fn unfold(value: &str) -> String {
    value.replace("\r\n", "").replace('\r', "")
}

/// Strict RFC 5322 mailbox-list check for one From field
/// (mailauth `fromSyntax === "valid"`): every top-level
/// comma part is an addr-spec or a name-addr with angle
/// brackets; routes and groups are not strict-valid here
/// because the list form is read through `headerFrom`.
fn strict_from_valid(field: &str) -> bool {
    let parts = split_top_level(field);
    !parts.is_empty() && parts.iter().all(|part| strict_mailbox(part.trim()))
}

fn split_top_level(field: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quote = false;
    let mut escaped = false;
    let mut comment_depth = 0usize;
    for ch in field.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if quote && ch == '\\' {
            current.push(ch);
            escaped = true;
            continue;
        }
        match ch {
            '"' if comment_depth == 0 => {
                quote = !quote;
                current.push(ch);
            }
            '(' if !quote => {
                comment_depth += 1;
                current.push(ch);
            }
            ')' if !quote && comment_depth > 0 => {
                comment_depth -= 1;
                current.push(ch);
            }
            ',' if !quote && comment_depth == 0 => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    parts.push(current);
    parts
}

/// One strict mailbox: an addr-spec, or display text plus
/// `<addr-spec>` (no route).
fn strict_mailbox(part: &str) -> bool {
    let cleaned = strip_comments(part);
    let part = cleaned.trim();
    if part.is_empty() {
        return false;
    }
    if let Some(open) = part.find('<') {
        let Some(close) = part.rfind('>') else {
            return false;
        };
        if close != part.len() - 1 || part.matches('<').count() != 1 {
            return false;
        }
        let inside = part[open + 1..close].trim();
        if inside.starts_with('@') {
            return false;
        }
        return valid_addr_spec(inside);
    }
    if part.matches('<').count() != 0 || part.matches('>').count() != 0 {
        return false;
    }
    // A bare addr-spec is one token (a quoted local part
    // may hold spaces inside its quotes).
    valid_addr_spec(part)
}

fn strip_comments(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    let mut quote = false;
    let mut escaped = false;
    let mut depth = 0usize;
    for ch in part.chars() {
        if escaped {
            if depth == 0 {
                out.push(ch);
            }
            escaped = false;
            continue;
        }
        if quote && ch == '\\' && depth == 0 {
            out.push(ch);
            escaped = true;
            continue;
        }
        match ch {
            '"' if depth == 0 => {
                quote = !quote;
                out.push(ch);
            }
            '(' if !quote => depth += 1,
            ')' if !quote && depth > 0 => depth -= 1,
            _ => {
                if depth == 0 {
                    out.push(ch);
                }
            }
        }
    }
    out
}

/// `local@domain` with dot-atom local and domain (or a
/// quoted local part).
fn valid_addr_spec(text: &str) -> bool {
    let Some(at) = rfind_unquoted_at(text) else {
        return false;
    };
    let (local, domain) = text.split_at(at);
    valid_local(local.trim()) && valid_domain(domain[1..].trim())
}

fn rfind_unquoted_at(text: &str) -> Option<usize> {
    let mut quote = false;
    let mut escaped = false;
    let mut last = None;
    for (idx, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quote => escaped = true,
            '"' => quote = !quote,
            '@' if !quote => last = Some(idx),
            _ => {}
        }
    }
    last
}

fn valid_local(local: &str) -> bool {
    if local.is_empty() {
        return false;
    }
    if local.starts_with('"') {
        return local.len() >= 2 && local.ends_with('"');
    }
    valid_dot_atom(local)
}

fn valid_domain(domain: &str) -> bool {
    !domain.is_empty() && valid_dot_atom(domain)
}

fn valid_dot_atom(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('.')
        && !text.ends_with('.')
        && !text.contains("..")
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-/=?^_`{|}~.".contains(c))
}
