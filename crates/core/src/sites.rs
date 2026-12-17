//! Who a request trusts, by site (TOOL-36): TS
//! `primitives/egress.ts` (`hostSite`, `urlSite`,
//! `normalizedHttpUrl`, `sitesInText`) over the public
//! suffix list in `data/public_suffixes.dat` — the matcher
//! tldts performs in TS, written out here (no suffix crate).
//! The registrable domain is the site; shared-host private
//! suffixes make each tenant its own site.

use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

const SUFFIX_DATA: &str = include_str!("data/public_suffixes.dat");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Section {
    Icann,
    Private,
}

struct SuffixList {
    icann: HashSet<String>,
    private: HashSet<String>,
}

fn suffix_list() -> &'static SuffixList {
    static LIST: OnceLock<SuffixList> = OnceLock::new();
    LIST.get_or_init(|| {
        let mut list = SuffixList {
            icann: HashSet::new(),
            private: HashSet::new(),
        };
        let mut section: Option<&mut HashSet<String>> = None;
        for line in SUFFIX_DATA.lines() {
            let line = line.trim();
            if line == "// ===BEGIN ICANN DOMAINS===" {
                section = Some(&mut list.icann);
            } else if line == "// ===BEGIN PRIVATE DOMAINS===" {
                section = Some(&mut list.private);
            } else if line == "// ===END ICANN DOMAINS==="
                || line == "// ===END PRIVATE DOMAINS==="
            {
                section = None;
            } else if !line.is_empty()
                && !line.starts_with("//")
                && let Some(set) = section.as_deref_mut()
            {
                set.insert(line.to_lowercase());
            }
        }
        list
    })
}

fn sets(allow_private: bool) -> Vec<(&'static HashSet<String>, Section)> {
    // SAFETY of the static: suffix_list() returns a 'static
    // reference to the OnceLock contents.
    let list: &'static SuffixList = suffix_list();
    let mut out = vec![(&list.icann, Section::Icann)];
    if allow_private {
        out.push((&list.private, Section::Private));
    }
    out
}

fn normalized_host(hostname: &str) -> Option<String> {
    let host = hostname.trim().to_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host).to_owned();
    (!host.is_empty()).then_some(host)
}

fn is_ip_or_bracketed(host: &str) -> bool {
    host.starts_with('[') || host.parse::<std::net::IpAddr>().is_ok()
}

/// The prevailing public suffix of `host` as a label count,
/// plus the section of the rule that matched (`None` on the
/// unknown-TLD fallback). Standard PSL matching: longest
/// rule wins, `!` exceptions win ties and shorten by one,
/// `*.` wildcards match one label.
fn suffix_labels(host: &str, allow_private: bool) -> Option<(usize, Option<Section>)> {
    let labels: Vec<&str> = host.split('.').collect();
    if labels.iter().any(|label| label.is_empty()) {
        return None;
    }
    // (matched label count, is_exception, section)
    let mut best: Option<(usize, bool, Section)> = None;
    for i in 0..labels.len() {
        let suffix = labels[i..].join(".");
        let matched = labels.len() - i;
        for (set, section) in sets(allow_private) {
            let mut consider = |is_exception: bool, len: usize| {
                let better = match &best {
                    None => true,
                    Some((best_len, best_exc, _)) => {
                        len > *best_len || (len == *best_len && is_exception && !*best_exc)
                    }
                };
                if better {
                    best = Some((len, is_exception, section));
                }
            };
            if set.contains(&suffix) {
                consider(false, matched);
            }
            if set.contains(&format!("!{suffix}")) {
                consider(true, matched);
            }
            if i + 1 < labels.len() {
                let wildcard = format!("*.{}", labels[i + 1..].join("."));
                if set.contains(&wildcard) {
                    consider(false, matched);
                }
            }
        }
    }
    Some(match best {
        Some((len, true, section)) => (len - 1, Some(section)),
        Some((len, false, section)) => (len, Some(section)),
        None => (1, None),
    })
}

fn registrable(host: &str, allow_private: bool) -> Option<String> {
    let (suffix_len, _section) = suffix_labels(host, allow_private)?;
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() > suffix_len {
        Some(labels[labels.len() - suffix_len - 1..].join("."))
    } else {
        None
    }
}

fn site_of(host: &str, allow_private: bool) -> Option<String> {
    if is_ip_or_bracketed(host) {
        return Some(host.to_owned());
    }
    registrable(host, allow_private)
}

/// The site a hostname belongs to: its registrable domain
/// (private suffixes included), the host itself when it has
/// none or is an IP literal.
pub fn host_site(hostname: &str) -> Option<String> {
    let host = normalized_host(hostname)?;
    Some(site_of(&host, true).unwrap_or(host))
}

/// The registrable domain on ICANN suffixes only (a private
/// suffix entry is not used: anyone can request one).
pub fn registrable_domain(hostname: &str) -> Option<String> {
    let host = normalized_host(hostname)?;
    site_of(&host, false)
}

/// Whether `hostname` is itself a public suffix, shared
/// hosts like `github.io` included.
pub fn is_public_suffix(hostname: &str) -> bool {
    let Some(host) = normalized_host(hostname) else {
        return false;
    };
    if is_ip_or_bracketed(&host) {
        return false;
    }
    suffix_labels(&host, true).is_some() && registrable(&host, true).is_none()
}

fn http_url(input: &str) -> Option<url::Url> {
    let url = url::Url::parse(input.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// The site an http(s) URL is sent to, or `None` for
/// anything else.
pub fn url_site(input: &str) -> Option<String> {
    let url = http_url(input)?;
    host_site(url.host_str()?)
}

/// The URL normalized the way it is compared and sent, or
/// `None` when it is not http(s).
pub fn normalized_http_url(input: &str) -> Option<String> {
    http_url(input).map(|url| url.to_string())
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_email_char(c: char) -> bool {
    !c.is_whitespace()
        && !"<> ()[]\\,:;\"@，；、！？".contains(c)
        && c != ' '
}

/// Char-index spans of http(s) links in `chars` (the untrimmed
/// regex match; trailing punctuation stays in the span).
fn link_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let boundary = i == 0 || !is_word_char(chars[i - 1]);
        let scheme_len = if boundary && starts_with_at(chars, i, "https://") {
            Some(8)
        } else if boundary && starts_with_at(chars, i, "http://") {
            Some(7)
        } else {
            None
        };
        if let Some(len) = scheme_len {
            let mut end = i + len;
            while end < chars.len()
                && !chars[end].is_whitespace()
                && !matches!(chars[end], '<' | '>' | '"' | '\'' | '`')
            {
                end += 1;
            }
            spans.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    spans
}

fn starts_with_at(chars: &[char], at: usize, needle: &str) -> bool {
    needle
        .chars()
        .enumerate()
        .all(|(offset, c)| chars.get(at + offset).is_some_and(|other| other.eq_ignore_ascii_case(&c)))
}

fn email_spans(chars: &[char], blanked: &[bool]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if blanked[i] || chars[i] != '@' {
            i += 1;
            continue;
        }
        // Left: quoted string, or a run of email chars not
        // preceded by an excluded char or whitespace.
        let left_start = if i >= 1 && chars[i - 1] == '"' {
            quoted_local_start(chars, i)
        } else {
            run_start(chars, blanked, i)
        };
        let Some(start) = left_start else {
            i += 1;
            continue;
        };
        if start == i {
            i += 1;
            continue;
        }
        // Right: [literal] or a run of email chars.
        let mut end = i + 1;
        if chars.get(end) == Some(&'[') {
            while end < chars.len() && chars[end] != ']' && chars[end] != '\n' && chars[end] != '\r' {
                end += 1;
            }
            if chars.get(end) == Some(&']') {
                end += 1;
            } else {
                i += 1;
                continue;
            }
        } else {
            while end < chars.len() && !blanked[end] && is_email_char(chars[end]) {
                end += 1;
            }
            if end == i + 1 {
                i += 1;
                continue;
            }
        }
        spans.push((start, end));
        i = end;
    }
    spans
}

fn run_start(chars: &[char], blanked: &[bool], at: usize) -> Option<usize> {
    let mut start = at;
    while start > 0 && !blanked[start - 1] && is_email_char(chars[start - 1]) {
        start -= 1;
    }
    (start < at).then_some(start)
}

/// The start of a quoted local part ending just before the
/// `@` at `at`: try each opening quote before it and parse
/// forward (escapes honoured) to the closing quote at
/// `at - 1`.
fn quoted_local_start(chars: &[char], at: usize) -> Option<usize> {
    if at == 0 || chars[at - 1] != '"' {
        return None;
    }
    let closing = at - 1;
    for start in 0..closing {
        if chars[start] != '"' {
            continue;
        }
        let mut j = start + 1;
        let reached = loop {
            if j >= closing {
                break j == closing && chars[j] == '"';
            }
            match chars[j] {
                '\\' => j += 2,
                '"' => break j == closing,
                '\n' | '\r' => break false,
                _ => j += 1,
            }
        };
        if reached {
            return Some(start);
        }
    }
    None
}

fn is_label_char(c: char) -> bool {
    c.is_alphanumeric() || c == '-'
}

fn is_domain_start_char(c: char) -> bool {
    c.is_alphabetic()
}

/// One domain label run starting at `i`: an alphanumeric,
/// then label chars, at most `max_len` long, ending
/// alphanumeric when longer than one. Returns the end index.
fn scan_label(chars: &[char], start: usize, max_len: usize) -> Option<usize> {
    if start >= chars.len() || !chars[start].is_alphanumeric() {
        return None;
    }
    let mut end = start + 1;
    while end < chars.len() && end - start < max_len && is_label_char(chars[end]) {
        end += 1;
    }
    if end - start > 1 && chars[end - 1] == '-' {
        end -= 1;
        if end == start + 1 && chars[start] == '-' {
            return None;
        }
    }
    if end == start + 1 || chars[end - 1].is_alphanumeric() {
        Some(end)
    } else {
        None
    }
}

/// The sites a person named in their own words: http(s)
/// links and bare domain names on a known public suffix.
/// Neither part of an email address names a site.
pub fn sites_in_text(text: &str) -> BTreeSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut sites = BTreeSet::new();
    let mut blanked = vec![false; chars.len()];

    for (start, end) in link_spans(&chars) {
        let mut trimmed_end = end;
        while trimmed_end > start
            && ".,;:!?)]}*~".contains(chars[trimmed_end - 1])
        {
            trimmed_end -= 1;
        }
        let link: String = chars[start..trimmed_end].iter().collect();
        if let Some(site) = url_site(&link) {
            sites.insert(site);
        }
        for slot in &mut blanked[start..end] {
            *slot = true;
        }
    }
    for (start, end) in email_spans(&chars, &blanked) {
        for slot in &mut blanked[start..end] {
            *slot = true;
        }
    }

    let mut i = 0;
    while i < chars.len() {
        if blanked[i] {
            i += 1;
            continue;
        }
        // Lookbehind: not preceded by letter/digit/mark/_/@/./-
        let preceded = i > 0
            && (chars[i - 1].is_alphanumeric() || matches!(chars[i - 1], '_' | '@' | '.' | '-'));
        if preceded || !chars[i].is_alphanumeric() {
            i += 1;
            continue;
        }
        // Parse (label '.')+ final_label, with regex-style
        // backtracking: collect the labels, then take the
        // last one as the final label when it qualifies
        // (letter first, at least two chars).
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut pos = i;
        while let Some(label_end) = scan_label(&chars, pos, 63) {
            spans.push((pos, label_end));
            if chars.get(label_end) == Some(&'.')
                && chars.get(label_end + 1).is_some_and(|c| c.is_alphanumeric())
            {
                pos = label_end + 1;
            } else {
                break;
            }
        }
        let mut matched_end: Option<usize> = None;
        if spans.len() >= 2 {
            let (final_start, final_end) = spans[spans.len() - 1];
            let qualifies = final_end - final_start >= 2
                && is_domain_start_char(chars[final_start])
                && chars[final_end - 1].is_alphanumeric();
            if qualifies {
                let blocked = chars
                    .get(final_end)
                    .is_some_and(|c| c.is_alphanumeric() || *c == '_' || *c == '-');
                if !blocked {
                    matched_end = Some(final_end);
                }
            }
        }
        match matched_end {
            Some(end) => {
                let candidate: String = chars[i..end].iter().collect();
                if let Some(hostname) = url::Url::parse(&format!("http://{candidate}"))
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_owned))
                {
                    let known = suffix_labels(&hostname, true)
                        .and_then(|(_len, section)| section);
                    if known.is_some()
                        && let Some(domain) = registrable(&hostname, true)
                    {
                        sites.insert(domain);
                    }
                }
                i = end;
            }
            None => i += 1,
        }
    }
    sites
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registrable_domains() {
        assert_eq!(host_site("docs.example.com"), Some("example.com".into()));
        assert_eq!(host_site("WWW.BBC.CO.UK."), Some("bbc.co.uk".into()));
        assert_eq!(host_site("alice.github.io"), Some("alice.github.io".into()));
        assert_eq!(host_site("a.b.ck"), Some("a.b.ck".into()));
        assert_eq!(host_site("www.ck"), Some("www.ck".into()));
        assert_eq!(host_site("127.0.0.1"), Some("127.0.0.1".into()));
        assert_eq!(registrable_domain("alice.github.io"), Some("github.io".into()));
        assert_eq!(registrable_domain("com"), None);
        assert!(is_public_suffix("co.uk"));
        assert!(is_public_suffix("github.io"));
        assert!(!is_public_suffix("example.com"));
        assert!(!is_public_suffix("127.0.0.1"));
    }

    #[test]
    fn url_sites() {
        assert_eq!(url_site("https://alice.github.io/x"), Some("alice.github.io".into()));
        assert_eq!(url_site("https://www.bbc.co.uk/news"), Some("bbc.co.uk".into()));
        assert_eq!(url_site("http://127.0.0.1:8080/a"), Some("127.0.0.1".into()));
        assert_eq!(url_site("ftp://example.com/file"), None);
        assert_eq!(url_site(" https://EXAMPLE.com./a "), Some("example.com".into()));
        assert_eq!(url_site("https://[2001:db8::1]:8443/a"), Some("[2001:db8::1]".into()));
        assert_eq!(normalized_http_url("HTTP://Example.COM"), Some("http://example.com/".into()));
    }

    #[test]
    fn sites_named_in_text() {
        let sites = sites_in_text("see https://docs.example.com/a?next=other.org, or mail bob@corp.net");
        assert!(sites.contains("example.com"), "{sites:?}");
        assert!(!sites.contains("other.org"), "link path names no site: {sites:?}");
        assert!(!sites.contains("corp.net"), "mail domain names no site: {sites:?}");
        let sites = sites_in_text("visit example.com or (www.test.org/path). Two: a.co.uk!");
        assert!(sites.contains("example.com"), "{sites:?}");
        assert!(sites.contains("test.org"), "{sites:?}");
        assert!(sites.contains("a.co.uk"), "{sites:?}");
        let sites = sites_in_text("domain，please：example.com，这");
        assert!(sites.contains("example.com"), "{sites:?}");
        let sites = sites_in_text("not a site: foo.zzzunknown and bar");
        assert!(!sites.contains("foo.zzzunknown"), "{sites:?}");
        assert!(sites.is_empty(), "{sites:?}");
    }
}
