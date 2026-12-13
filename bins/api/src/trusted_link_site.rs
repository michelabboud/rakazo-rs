//! Site normalization for the trusted-link prompt, matching core/primitives/egress.ts.

use std::{collections::HashMap, sync::LazyLock};

use url::{Host, Url};

#[derive(Default)]
struct SuffixNode {
    children: HashMap<&'static str, SuffixNode>,
    is_rule: bool,
}

impl SuffixNode {
    fn insert(&mut self, rule: &'static str) {
        let mut node = self;
        for label in rule.rsplit('.') {
            node = node.children.entry(label).or_default();
        }
        node.is_rule = true;
    }

    fn deepest_match(&self, host: &str) -> Option<usize> {
        let mut node = self;
        let mut start = host.len();
        let mut matched = None;
        for label in host.rsplit('.') {
            start -= label.len();
            // tldts follows an exact branch before considering a wildcard.
            let Some(child) = node.children.get(label).or_else(|| node.children.get("*")) else {
                break;
            };
            if child.is_rule {
                matched = Some(start);
            }
            node = child;
            start = start.saturating_sub(1);
        }
        matched
    }
}

#[derive(Default)]
struct SuffixRules {
    rules: SuffixNode,
    exceptions: SuffixNode,
}

static SUFFIXES: LazyLock<SuffixRules> = LazyLock::new(|| {
    let mut suffixes = SuffixRules::default();
    for rule in include_str!("trusted_link_suffixes.dat")
        .lines()
        .filter(|line| !line.starts_with("//"))
        .flat_map(str::split_whitespace)
    {
        if let Some(exception) = rule.strip_prefix('!') {
            suffixes.exceptions.insert(exception);
        } else {
            suffixes.rules.insert(rule);
        }
    }
    suffixes
});

pub(crate) fn url_site(input: &str) -> Option<String> {
    let url = Url::parse(crate::rpc_pg::trim(input)).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    match url.host()? {
        Host::Domain(host) => {
            let host = host.strip_suffix('.').unwrap_or(host);
            (!host.is_empty()).then(|| registrable_site(host).to_owned())
        }
        Host::Ipv4(_) | Host::Ipv6(_) => url.host_str().map(str::to_owned),
    }
}

fn registrable_site(host: &str) -> &str {
    let trimmed = host.trim_end_matches('.');
    if let Some(exception) = SUFFIXES.exceptions.deepest_match(trimmed) {
        return &trimmed[exception..];
    }
    let left_label = |end| trimmed[..end].rfind('.').map_or(0, |dot| dot + 1);
    let suffix = SUFFIXES
        .rules
        .deepest_match(trimmed)
        .unwrap_or_else(|| left_label(trimmed.len()));
    if suffix == 0 {
        // TypeScript keeps the host when it has no registrable domain.
        return host;
    }
    &trimmed[left_label(suffix - 1)..]
}

#[cfg(test)]
mod tests {
    use super::url_site;

    #[test]
    fn pg_trusted_site_uses_whatwg_urls_and_private_suffixes() {
        for (url, site) in [
            (" HTTPS://docs.example.com:443/path ", "example.com"),
            (
                "https://docs.alice.s3.amazonaws.com/",
                "alice.s3.amazonaws.com",
            ),
            ("https://docs.alice.github.io/", "alice.github.io"),
            ("https://docs.bbc.co.uk/", "bbc.co.uk"),
            ("https://a.b.ck/", "a.b.ck"),
            ("https://a.www.ck/", "www.ck"),
            ("https://ex.futurecms.at/", "futurecms.at"),
            ("https://example.com../", "example.com"),
            ("https://co.uk/", "co.uk"),
            ("https://docs.bücher.example/", "xn--bcher-kva.example"),
            ("http://203.0.113.7:8080/", "203.0.113.7"),
            ("http://[2001:db8::1]/", "[2001:db8::1]"),
            ("http://localhost:3000/", "localhost"),
        ] {
            assert_eq!(url_site(url).as_deref(), Some(site));
        }
        for invalid in [
            "https://example.com:bad/path",
            "mailto:owner@example.com",
            "/threads/1",
        ] {
            assert_eq!(url_site(invalid), None);
        }
    }
}
