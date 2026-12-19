//! The Archil object interface (TOOL-42): path-style S3 calls
//! against `/{diskId}/{key}` with the bearer API key and
//! `x-archil-*` POSIX headers, plus the ListObjectsV2/Delete
//! XML the package speaks. Split out of `archil.rs` for the
//! file-size ratchet.

use std::collections::HashMap;

use crate::computers::SandboxError;

use super::archil::{ArchilRemoteDiskProvider, not_found_file, percent_encode, s3_error};

pub(crate) struct ListPage {
    pub(crate) objects: Vec<(String, u64)>,
    pub(crate) common_prefixes: Vec<String>,
    pub(crate) next_token: Option<String>,
}

fn xml_tag<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        match after.find(&close) {
            Some(end) => {
                out.push(&after[..end]);
                rest = &after[end + close.len()..];
            }
            None => break,
        }
    }
    out
}

fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn parse_list_page(xml: &str) -> ListPage {
    let mut objects = Vec::new();
    for block in xml_tag(xml, "Contents") {
        let key = xml_tag(block, "Key")
            .first()
            .map(|k| xml_unescape(k))
            .unwrap_or_default();
        let size = xml_tag(block, "Size")
            .first()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        objects.push((key, size));
    }
    let common_prefixes = xml_tag(xml, "CommonPrefixes")
        .iter()
        .filter_map(|block| xml_tag(block, "Prefix").first().map(|p| xml_unescape(p)))
        .collect();
    let truncated = xml_tag(xml, "IsTruncated")
        .first()
        .map(|v| v.trim() == "true")
        .unwrap_or(false);
    let next_token = if truncated {
        xml_tag(xml, "NextContinuationToken")
            .first()
            .map(|t| xml_unescape(t))
    } else {
        None
    };
    ListPage {
        objects,
        common_prefixes,
        next_token,
    }
}

pub(crate) fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// One object call's parts (the package's path-style S3 shape).
pub(crate) struct S3Call<'a> {
    pub(crate) disk_id: &'a str,
    pub(crate) key: &'a str,
    pub(crate) query: &'a str,
    pub(crate) body: Option<Vec<u8>>,
    pub(crate) content_type: Option<&'a str>,
    pub(crate) headers: &'a [(String, String)],
}

impl ArchilRemoteDiskProvider {
    pub(crate) async fn s3_request(
        &self,
        method: reqwest::Method,
        call: S3Call<'_>,
    ) -> Result<(u16, Vec<u8>, HashMap<String, String>), SandboxError> {
        let S3Call {
            disk_id,
            key,
            query,
            body,
            content_type,
            headers: extra_headers,
        } = call;
        let mut url = self.s3_url(disk_id, key);
        if !query.is_empty() {
            url.push_str(query);
        }
        let mut req = self
            .http
            .request(method, url)
            .header("Authorization", format!("Bearer {}", self.cfg.api_key))
            .header("User-Agent", "archil-js/1.19.0");
        if let Some(content_type) = content_type {
            req = req.header("Content-Type", content_type);
        }
        for (name, value) in extra_headers {
            req = req.header(name.as_str(), value.as_str());
        }
        if let Some(body) = body {
            req = req.body(body);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        let status = resp.status().as_u16();
        let headers: HashMap<String, String> = resp
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_ascii_lowercase(),
                    v.to_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        Ok((status, bytes.to_vec(), headers))
    }

    async fn list_objects_page(
        &self,
        disk_id: &str,
        prefix: Option<&str>,
        recursive: bool,
        token: Option<&str>,
    ) -> Result<ListPage, SandboxError> {
        let mut query = String::from("?list-type=2");
        if let Some(prefix) = prefix {
            query.push_str(&format!("&prefix={}", percent_encode(prefix)));
        }
        if !recursive {
            query.push_str("&delimiter=%2F");
        }
        if let Some(token) = token {
            query.push_str(&format!("&continuation-token={}", percent_encode(token)));
        }
        let (status, body, _) = self
            .s3_request(
                reqwest::Method::GET,
                S3Call {
                    disk_id,
                    key: "",
                    query: &query,
                    body: None,
                    content_type: None,
                    headers: &[],
                },
            )
            .await?;
        if status != 200 {
            return Err(s3_error(status, &body));
        }
        Ok(parse_list_page(&String::from_utf8_lossy(&body)))
    }

    pub(crate) async fn list_all_pages(
        &self,
        disk_id: &str,
        prefix: Option<&str>,
        recursive: bool,
    ) -> Result<Vec<ListPage>, SandboxError> {
        let mut pages = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let page = self
                .list_objects_page(disk_id, prefix, recursive, token.as_deref())
                .await?;
            let next = page.next_token.clone();
            pages.push(page);
            match next {
                Some(next) if Some(&next) != token.as_ref() => token = Some(next),
                _ => return Ok(pages),
            }
        }
    }

    pub(crate) async fn get_object(
        &self,
        disk_id: &str,
        key: &str,
    ) -> Result<Vec<u8>, SandboxError> {
        let (status, body, _) = self
            .s3_request(
                reqwest::Method::GET,
                S3Call {
                    disk_id,
                    key,
                    query: "",
                    body: None,
                    content_type: None,
                    headers: &[],
                },
            )
            .await?;
        if status == 404 {
            return Err(not_found_file(key));
        }
        if status != 200 {
            return Err(s3_error(status, &body));
        }
        Ok(body)
    }

    pub(crate) async fn head_object_size(
        &self,
        disk_id: &str,
        key: &str,
    ) -> Result<Option<u64>, SandboxError> {
        let (status, body, headers) = self
            .s3_request(
                reqwest::Method::HEAD,
                S3Call {
                    disk_id,
                    key,
                    query: "",
                    body: None,
                    content_type: None,
                    headers: &[],
                },
            )
            .await?;
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            return Err(s3_error(status, &body));
        }
        Ok(Some(
            headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
        ))
    }

    pub(crate) async fn put_object(
        &self,
        disk_id: &str,
        key: &str,
        content: &[u8],
        executable: bool,
    ) -> Result<(), SandboxError> {
        let mode = if executable { 0o755 } else { 0o644 };
        let headers = vec![
            ("x-archil-mode".to_owned(), format!("{mode:o}")),
            ("x-archil-uid".to_owned(), "1000".to_owned()),
            ("x-archil-gid".to_owned(), "1000".to_owned()),
        ];
        let (status, body, _) = self
            .s3_request(
                reqwest::Method::PUT,
                S3Call {
                    disk_id,
                    key,
                    query: "",
                    body: Some(content.to_vec()),
                    content_type: Some("application/octet-stream"),
                    headers: &headers,
                },
            )
            .await?;
        if status != 200 {
            return Err(s3_error(status, &body));
        }
        Ok(())
    }
}
