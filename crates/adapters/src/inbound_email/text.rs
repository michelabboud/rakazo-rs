//! Body text rules (MSG-29, TS
//! `packages/adapters/src/email/inbound-email-text.ts` and
//! the `htmlTextWithOmissions` walk of keyless-http-web):
//! plain-text cleaning, the hidden-text and signature
//! omissions, and the 20,000-unit limits. The HTML walk
//! runs in three snapshots (before hidden removal, after
//! it, after the signature omission) over one parsed tree,
//! which reproduces the jsdom mutation order.

use scraper::Html;
use scraper::node::Node;

/// Longest body kept in any one kept form (TS
/// `INBOUND_EMAIL_TEXT_MAX_CHARS`), in UTF-16 units like
/// TS string lengths.
pub const INBOUND_EMAIL_TEXT_MAX_CHARS: usize = 20_000;
const MAX_BODY_SCAN_CHARS: usize = INBOUND_EMAIL_TEXT_MAX_CHARS * 10;

/// The four kept forms of one mail body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BodyText {
    pub key_text: String,
    pub text: String,
    pub whole_text: String,
    pub model_text: String,
}

/// UTF-16 length, the unit TS `.length` counts in.
fn utf16_len(text: &str) -> usize {
    text.chars().map(|c| c.len_utf16()).sum()
}

/// TS `sliceWellFormed`: a prefix of at most `end` UTF-16
/// units, backing off one unit rather than splitting a
/// surrogate pair.
fn slice_well_formed(text: &str, end: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let width = ch.len_utf16();
        if units + width > end {
            break;
        }
        units += width;
        out.push(ch);
    }
    out
}

fn limit_body(text: &str, max: usize) -> String {
    if utf16_len(text) > max {
        format!("{}\n[…]", slice_well_formed(text, max))
    } else {
        text.to_owned()
    }
}

/// JS `String.slice(0, n)` on UTF-16 units, well-formed.
fn slice_units(text: &str, max: usize) -> &str {
    let mut units = 0usize;
    for (idx, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if units + width > max {
            return &text[..idx];
        }
        units += width;
    }
    text
}

/// The plain and HTML faces of one mail (TS
/// `inboundEmailBodyText`).
pub fn inbound_email_body_text(plain_text: Option<&str>, raw_html: Option<&str>) -> BodyText {
    let plain = plain_text.map(|t| t.trim()).unwrap_or_default();
    let plain_for_prompt = clean_plain_text(slice_units(plain, MAX_BODY_SCAN_CHARS));
    if let Some(raw_html) = raw_html.filter(|h| !h.is_empty()) {
        let snapshots = html_text_with_omissions(slice_units(raw_html, MAX_BODY_SCAN_CHARS));
        let original_text = &snapshots.0;
        let text = &snapshots.1;
        let filtered_text = &snapshots.2;
        if !filtered_text.is_empty() || plain.is_empty() {
            let cut = if utf16_len(raw_html) > MAX_BODY_SCAN_CHARS {
                "\n[…]"
            } else {
                ""
            };
            let whole_text = format!("{text}{cut}");
            let html_for_prompt = format!("{filtered_text}{cut}");
            // Hidden text from a stylesheet can consume the
            // first prompt without helping the bot.
            let complete_plain_fits = utf16_len(plain) <= MAX_BODY_SCAN_CHARS
                && !plain_for_prompt.is_empty()
                && utf16_len(&plain_for_prompt) <= INBOUND_EMAIL_TEXT_MAX_CHARS;
            let html_was_cut =
                !cut.is_empty() || utf16_len(&html_for_prompt) > INBOUND_EMAIL_TEXT_MAX_CHARS;
            return BodyText {
                // Relays can retry a message stored by the
                // plain-text-first parser.
                key_text: limit_body(
                    if plain.is_empty() {
                        original_text
                    } else {
                        plain
                    },
                    INBOUND_EMAIL_TEXT_MAX_CHARS,
                ),
                text: limit_body(&whole_text, INBOUND_EMAIL_TEXT_MAX_CHARS),
                whole_text,
                model_text: if complete_plain_fits && html_was_cut {
                    plain_for_prompt
                } else {
                    limit_body(&html_for_prompt, INBOUND_EMAIL_TEXT_MAX_CHARS)
                },
            };
        }
    }
    let text = limit_body(plain, INBOUND_EMAIL_TEXT_MAX_CHARS);
    BodyText {
        key_text: text.clone(),
        text,
        whole_text: limit_body(plain, MAX_BODY_SCAN_CHARS),
        model_text: limit_body(&plain_for_prompt, INBOUND_EMAIL_TEXT_MAX_CHARS),
    }
}

/// Split like JS `text.split(/\r\n|\r|\n/)`.
fn split_js_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                lines.push(&text[start..i]);
                i += if bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                start = i;
            }
            b'\n' => {
                lines.push(&text[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    lines.push(&text[start..]);
    lines
}

fn is_forward_marker(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    if lower == "begin forwarded message:" {
        return true;
    }
    let sided = |text: &str, core: &str| -> bool {
        let Some(rest) = text.strip_prefix(core) else {
            return false;
        };
        let lead = text.len() - rest.len();
        lead >= 1
            && text[..lead].chars().all(|c| c == '-')
            && !rest.is_empty()
            && rest.chars().all(|c| c == '-')
    };
    if sided(&lower, " forwarded message ") {
        return true;
    }
    // [-_]+ Original Message [-_]+
    let Some(mid) = lower.find(" original message ") else {
        return false;
    };
    let (lead, rest) = lower.split_at(mid);
    !lead.is_empty()
        && lead.chars().all(|c| c == '-' || c == '_')
        && !rest.is_empty()
        && rest[1..].chars().all(|c| c == '-' || c == '_')
        && rest[1..].len() >= 2
}

/// TS `cleanPlainText`.
pub fn clean_plain_text(text: &str) -> String {
    let lines = split_js_lines(text);
    // A forwarded body can be the whole reason the mail
    // reached the bot. Keep it even when a signature comes
    // before it or its lines are prefixed as a quote.
    let forward = lines.iter().position(|line| is_forward_marker(line.trim()));
    let signature = lines.iter().position(|line| *line == "-- ");
    if let Some(signature) = signature
        && signature > 0
        && forward.is_none_or(|f| signature < f)
    {
        let mut kept: Vec<&str> = lines[..signature].to_vec();
        if let Some(forward) = forward {
            kept.extend_from_slice(&lines[forward..]);
        }
        return kept.join("\n").trim().to_owned();
    }
    // Strip only a trailing quoted reply with an attribution
    // and a reply of its own above it.
    let last_unquoted = lines.iter().rposition(|line| {
        let value = line.trim();
        !value.is_empty() && !value.starts_with('>')
    });
    if forward.is_none()
        && let Some(last) = last_unquoted
        && last > 0
        && is_wrote_line(lines[last].trim())
        && lines[last + 1..]
            .iter()
            .any(|line| line.trim_start().starts_with('>'))
    {
        return lines[..last].join("\n").trim().to_owned();
    }
    text.trim().to_owned()
}

/// `/^On .+ wrote:$/i` on an already-trimmed line.
fn is_wrote_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("on ") && lower.ends_with(" wrote:") && lower.len() > "on  wrote:".len()
}

/// TS `normalizeArticleText`.
fn normalize_article_text(text: &str) -> String {
    // Collapse runs of spaces/tabs to one space.
    let mut collapsed = String::with_capacity(text.len());
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == ' ' || ch == '\t' {
            run += 1;
            if run == 1 {
                collapsed.push(ch);
            }
        } else {
            run = 0;
            collapsed.push(ch);
        }
    }
    // One space/tab before a newline goes.
    let collapsed = collapsed.replace(" \n", "\n").replace("\t\n", "\n");
    // Three or more newlines become two.
    let mut out = String::with_capacity(collapsed.len());
    let mut newlines = 0usize;
    for ch in collapsed.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push(ch);
            }
        } else {
            newlines = 0;
            out.push(ch);
        }
    }
    out.trim().to_owned()
}

/// The three snapshots of the TS walk: before hidden
/// removal, after it (with link targets), and after the
/// signature omission.
pub fn html_text_with_omissions(html: &str) -> (String, String, String) {
    let document = Html::parse_document(html);
    let root = document.tree.root();
    let original = normalize_article_text(&collect_text(root, 0));
    let text = normalize_article_text(&collect_text(root, 1));
    let filtered = normalize_article_text(&collect_text(root, 2));
    (original, text, filtered)
}

fn collect_text(node: ego_tree::NodeRef<'_, Node>, stage: u8) -> String {
    let mut out = String::new();
    collect_into(node, stage, &mut out);
    out
}

fn collect_into(node: ego_tree::NodeRef<'_, Node>, stage: u8, out: &mut String) {
    match node.value() {
        Node::Text(text) => out.push_str(&text.text),
        Node::Element(element) => {
            let tag = element.name.local.as_ref();
            if matches!(tag, "head" | "script" | "style" | "template") {
                return;
            }
            if stage >= 1 && is_hidden(element) {
                return;
            }
            if stage >= 2 && is_signature_omission(element) {
                return;
            }
            if tag == "br" {
                out.push('\n');
                return;
            }
            for child in node.children() {
                collect_into(child, stage, out);
            }
            if stage >= 1 && matches!(tag, "blockquote" | "hr") {
                out.push('\n');
            }
            if stage >= 1 && matches!(tag, "td" | "th") {
                out.push('\t');
            }
            if matches!(
                tag,
                "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            ) {
                out.push('\n');
            }
            if stage >= 1
                && tag == "a"
                && let Some(href) = attr(element, "href")
            {
                let href = href.trim();
                let lower = href.to_ascii_lowercase();
                if (lower.starts_with("http://") || lower.starts_with("https://"))
                    && link_text(node).trim() != href
                {
                    out.push_str(&format!(" ({href})"));
                }
            }
        }
        _ => {
            for child in node.children() {
                collect_into(child, stage, out);
            }
        }
    }
}

/// `link.textContent` as the TS walk reads it when the
/// href is appended: descendant text, script subtrees
/// already gone.
fn link_text(node: ego_tree::NodeRef<'_, Node>) -> String {
    fn walk(node: ego_tree::NodeRef<'_, Node>, out: &mut String) {
        match node.value() {
            Node::Text(text) => out.push_str(&text.text),
            Node::Element(element)
                if matches!(
                    element.name.local.as_ref(),
                    "head" | "script" | "style" | "template"
                ) => {}
            _ => {
                for child in node.children() {
                    walk(child, out);
                }
            }
        }
    }
    let mut out = String::new();
    for child in node.children() {
        walk(child, &mut out);
    }
    out
}

fn attr<'a>(element: &'a scraper::node::Element, name: &str) -> Option<&'a str> {
    element
        .attrs
        .iter()
        .find(|(key, _)| key.local.as_ref() == name)
        .map(|(_, value)| value.as_ref())
}

/// The `[hidden]` / `display:none` / `visibility:hidden` /
/// `font-size: 0` removal rule.
fn is_hidden(element: &scraper::node::Element) -> bool {
    if attr(element, "hidden").is_some() {
        return true;
    }
    let Some(style) = attr(element, "style") else {
        return false;
    };
    for declaration in style.split(';') {
        let Some((key, value)) = declaration.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "display" if value.eq_ignore_ascii_case("none") => return true,
            "visibility" if value.eq_ignore_ascii_case("hidden") => return true,
            "font-size" if parse_float_zero(value) => return true,
            _ => {}
        }
    }
    false
}

/// JS `Number.parseFloat(value) === 0` (leading numeric
/// prefix; NaN never equals zero).
fn parse_float_zero(value: &str) -> bool {
    let text = value.trim_start();
    let mut end = 0usize;
    let bytes = text.as_bytes();
    if bytes.first() == Some(&b'+') || bytes.first() == Some(&b'-') {
        end += 1;
    }
    let mut digits = false;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
        digits = true;
    }
    if bytes.get(end) == Some(&b'.') {
        end += 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
            digits = true;
        }
    }
    if !digits {
        return false;
    }
    text[..end]
        .parse::<f64>()
        .map(|n| n == 0.0)
        .unwrap_or(false)
}

/// The signature omission selector: `.gmail_signature,
/// .gmail_signature_prefix, [data-smartmail='gmail_signature'],
/// [id='Signature'], [id='signature']`.
fn is_signature_omission(element: &scraper::node::Element) -> bool {
    if let Some(class) = attr(element, "class")
        && class
            .split_whitespace()
            .any(|c| c == "gmail_signature" || c == "gmail_signature_prefix")
    {
        return true;
    }
    if attr(element, "data-smartmail") == Some("gmail_signature") {
        return true;
    }
    matches!(attr(element, "id"), Some("Signature") | Some("signature"))
}
