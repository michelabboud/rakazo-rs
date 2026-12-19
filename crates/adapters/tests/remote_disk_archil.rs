//! TOOL-42 acceptance for the Archil provider: a local HTTP
//! server plays the control plane and the S3 endpoint. Named
//! cases: create revokes the creation-time token (T42-3),
//! mount mints a per-session token and reclaims orphaned
//! delegations (T42-6), owned-disk listing is prefix-filtered
//! and paged (T42-10), exports prune cache-tagged directories
//! and report oversized files by size (T42-4).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use rakazo_adapters::computers::{PortableFile, SandboxError};
use rakazo_adapters::remote_disk::archil::{
    ArchilConfig, ArchilRemoteDiskProvider, remote_disk_provider_from_env,
};
use rakazo_adapters::remote_disk::{DiskExportOptions, RemoteDiskProvider};
use rakazo_adapters::types::AbortSignal;

#[derive(Default, Clone)]
struct Recorded {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Recorded {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

struct Stub {
    addr: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Stub {
    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
    fn paths(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect()
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..count]);
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut method = String::new();
    let mut path = String::new();
    let mut headers: HashMap<String, String> = HashMap::new();
    for (i, line) in headers_text.lines().enumerate() {
        if i == 0 {
            let mut parts = line.split_whitespace();
            method = parts.next().unwrap_or_default().to_owned();
            path = parts.next().unwrap_or_default().to_owned();
        } else if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[header_end..].to_vec();
    while body.len() < length {
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..count]);
    }
    body.truncate(length);
    Some(Recorded {
        method,
        path,
        headers,
        body,
    })
}

async fn respond(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

type Answer = Option<(u16, String, Vec<u8>)>;

async fn start<F>(handler: F) -> Stub
where
    F: Fn(Recorded) -> Answer + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(handler);
    let recorded_clone = recorded.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let handler = handler.clone();
            let recorded = recorded_clone.clone();
            tokio::spawn(async move {
                let Some(req) = read_request(&mut stream).await else {
                    return;
                };
                recorded.lock().unwrap().push(req.clone());
                if let Some((status, content_type, body)) = handler(req) {
                    respond(&mut stream, status, &content_type, &body).await;
                }
            });
        }
    });
    Stub {
        addr: format!("http://{addr}"),
        requests: recorded,
    }
}

fn json_answer(status: u16, value: Value) -> (u16, String, Vec<u8>) {
    (
        status,
        "application/json".to_owned(),
        value.to_string().into_bytes(),
    )
}

fn disk_body() -> Value {
    json!({
        "id": "disk-1",
        "name": "rakazo-0123456789abcdef",
        "region": "aws-us-east-1",
        "createdAt": "2026-01-01T00:00:00Z",
        "status": "active",
    })
}

fn provider(stub: &Stub) -> ArchilRemoteDiskProvider {
    ArchilRemoteDiskProvider::with_urls("key-1", &stub.addr)
}

fn signal() -> AbortSignal {
    AbortSignal::new()
}

#[test]
fn archil_config_from_env_validates() {
    let mut env: HashMap<String, String> = HashMap::new();
    match ArchilConfig::from_env(&env) {
        Err(error) => assert!(
            error
                .to_string()
                .contains("REMOTE_DISK_API_KEY is required"),
            "{error}"
        ),
        Ok(_) => panic!("missing key must fail"),
    }
    env.insert("REMOTE_DISK_API_KEY".into(), "  ".into());
    assert!(ArchilConfig::from_env(&env).is_err());
    env.insert("REMOTE_DISK_API_KEY".into(), "key-1".into());
    env.insert("REMOTE_DISK_REGION".into(), "EU West!".into());
    assert!(ArchilConfig::from_env(&env).is_err());
    env.insert("REMOTE_DISK_REGION".into(), "aws-eu-west-1".into());
    env.insert("REMOTE_DISK_PREFIX".into(), "team homes!".into());
    assert!(ArchilConfig::from_env(&env).is_err());
    env.insert("REMOTE_DISK_PREFIX".into(), "team".into());
    let cfg = ArchilConfig::from_env(&env).unwrap();
    assert_eq!(cfg.prefix, "team-");
    assert_eq!(
        cfg.control_base,
        "https://control.green.eu-west-1.aws.prod.archil.com"
    );
    assert_eq!(
        cfg.s3_base,
        "https://s3.green.eu-west-1.aws.prod.archil.com"
    );
    env.insert("REMOTE_DISK_ENDPOINT".into(), "http://203.0.113.9".into());
    assert!(ArchilConfig::from_env(&env).is_err());
    env.insert(
        "REMOTE_DISK_ENDPOINT".into(),
        "http://127.0.0.1:9000".into(),
    );
    let cfg = ArchilConfig::from_env(&env).unwrap();
    assert_eq!(cfg.control_base, "http://127.0.0.1:9000");
    assert!(
        remote_disk_provider_from_env(&HashMap::new())
            .unwrap()
            .is_none()
    );
    let mut bad: HashMap<String, String> = HashMap::new();
    bad.insert("REMOTE_DISK_PROVIDER".into(), "other".into());
    assert!(remote_disk_provider_from_env(&bad).is_err());
}

#[tokio::test]
async fn archil_create_disk_revokes_creation_token() {
    let stub = start(
        |req: Recorded| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/api/disks") => Some(json_answer(
                200,
                json!({
                    "diskId": "disk-1",
                    "authorizedUsers": [{"token": "root-token", "identifier": "tok-root"}],
                }),
            )),
            ("DELETE", "/api/disks/disk-1/users/token?identifier=tok-root") => {
                Some((200, "application/json".to_owned(), b"{}".to_vec()))
            }
            _ => Some(json_answer(404, json!({"message": "nope"}))),
        },
    )
    .await;
    let disk_id = provider(&stub)
        .create_disk("home_1", &signal())
        .await
        .unwrap();
    assert_eq!(disk_id, "disk-1");
    let requests = stub.requests();
    let create = &requests[0];
    assert_eq!(create.header("authorization"), Some("Bearer key-1"));
    let body = create.json();
    let name = body["name"].as_str().unwrap().to_owned();
    assert!(name.starts_with("rakazo-"), "{name}");
    assert_eq!(name.len(), "rakazo-".len() + 16);
    assert_eq!(body["rootAttrs"]["mode"], 0o755);
    assert_eq!(body["rootAttrs"]["uid"], 1000);
    assert!(
        stub.paths()
            .iter()
            .any(|p| p == "DELETE /api/disks/disk-1/users/token?identifier=tok-root")
    );
}

#[tokio::test]
async fn archil_issue_mount_reclaims_orphans_and_mints() {
    let stub = start(
        |req: Recorded| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/disks/disk-1") => Some(json_answer(200, disk_body())),
            ("GET", "/api/disks/disk-1/delegations") => Some(json_answer(
                200,
                json!({"delegations": [
                    {"clientId": "c1", "inodeId": 7, "isOrphaned": true},
                    {"clientId": "c2", "inodeId": 8, "isOrphaned": false},
                ]}),
            )),
            ("POST", "/api/disks/disk-1/revoke-delegation") => Some(json_answer(200, json!({}))),
            ("POST", "/api/disks/disk-1/users") => Some(json_answer(
                200,
                json!({"token": "mount-token-1", "identifier": "tok-1"}),
            )),
            _ => Some(json_answer(404, json!({"message": "nope"}))),
        },
    )
    .await;
    let mount = provider(&stub)
        .issue_mount("disk-1", "e2b-abc$def", &signal())
        .await
        .unwrap();
    assert_eq!(mount.token_id, "tok-1");
    assert_eq!(mount.env_token, "mount-token-1");
    assert!(
        mount.mount_script.contains("archil"),
        "{}",
        mount.mount_script
    );
    assert!(
        mount.mount_script.contains("rakazo-0123456789abcdef"),
        "{}",
        mount.mount_script
    );
    assert!(mount.mount_script.contains("aws-us-east-1"));
    assert!(mount.mount_script.contains("ARCHIL_MOUNT_TOKEN"));
    assert!(mount.unmount_script.contains("unmount"));
    let requests = stub.requests();
    let revoke = requests
        .iter()
        .find(|r| r.path.contains("revoke-delegation"))
        .expect("orphan revoked");
    assert_eq!(revoke.json()["clientId"], "c1");
    let mint = requests
        .iter()
        .find(|r| r.path == "/api/disks/disk-1/users")
        .expect("token minted");
    assert_eq!(mint.json()["nickname"], "rakazo-e2b-abcdef");
}

#[tokio::test]
async fn archil_revoke_and_delete_tolerate_404() {
    let stub = start(|_req: Recorded| Some(json_answer(404, json!({"message": "gone"})))).await;
    let p = provider(&stub);
    p.revoke_mount("disk-x", "tok", &signal()).await.unwrap();
    p.delete_disk("disk-x", &signal()).await.unwrap();
}

fn list_xml() -> String {
    "<ListBucketResult><IsTruncated>false</IsTruncated>\
     <Contents><Key>dir/a.txt</Key><Size>5</Size></Contents>\
     <Contents><Key>dir/empty/</Key><Size>0</Size></Contents>\
     <CommonPrefixes><Prefix>dir/sub/</Prefix></CommonPrefixes>\
     </ListBucketResult>"
        .to_owned()
}

#[tokio::test]
async fn archil_list_read_write_delete() {
    let stub = start(|req: Recorded| {
        let path = req.path.split('?').next().unwrap_or("").to_owned();
        match (req.method.as_str(), path.as_str()) {
            ("GET", "/api/disks/disk-1") => Some(json_answer(200, disk_body())),
            ("GET", "/disk-1") => {
                Some((200, "application/xml".to_owned(), list_xml().into_bytes()))
            }
            ("PUT", "/disk-1/dir/new.txt") => Some((200, "text/plain".to_owned(), Vec::new())),
            ("HEAD", "/disk-1/dir/a.txt") => Some((200, "text/plain".to_owned(), Vec::new())),
            ("GET", "/disk-1/dir/a.txt") => Some((
                200,
                "application/octet-stream".to_owned(),
                b"hello".to_vec(),
            )),
            ("POST", "/disk-1") => Some((
                200,
                "application/xml".to_owned(),
                b"<DeleteResult/>".to_vec(),
            )),
            _ => Some((404, "application/xml".to_owned(), Vec::new())),
        }
    })
    .await;
    let p = provider(&stub);
    let entries = p.list_files("disk-1", "dir", &signal()).await.unwrap();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(entries[0].path, "dir/a.txt");
    assert_eq!(entries[1].path, "dir/sub");
    assert_eq!(entries[1].kind, "dir");

    let bytes = p
        .read_file("disk-1", "dir/a.txt", None, &signal())
        .await
        .unwrap();
    assert_eq!(bytes, b"hello");

    let file = PortableFile {
        path: "dir/new.txt".into(),
        content: b"x".to_vec(),
        executable: true,
    };
    p.write_file("disk-1", &file, &signal()).await.unwrap();
    let all_requests = stub.requests();
    let put = all_requests
        .iter()
        .find(|r| r.method == "PUT")
        .expect("put recorded");
    assert_eq!(put.path, "/disk-1/dir/new.txt");
    assert_eq!(put.header("x-archil-mode"), Some("755"));
    assert_eq!(put.header("x-archil-uid"), Some("1000"));

    p.delete_files("disk-1", &["dir/a.txt".to_owned()], &signal())
        .await
        .unwrap();
    let all_after = stub.requests();
    let delete = all_after
        .iter()
        .find(|r| r.path.contains("delete"))
        .expect("delete recorded");
    let body = String::from_utf8_lossy(&delete.body).into_owned();
    assert!(body.contains("<Key>dir/a.txt</Key>"), "{body}");
}

#[tokio::test]
async fn archil_read_file_missing_and_too_large() {
    let stub = start(|req: Recorded| {
        let path = req.path.split('?').next().unwrap_or("").to_owned();
        match (req.method.as_str(), path.as_str()) {
            ("GET", "/api/disks/disk-1") => Some(json_answer(200, disk_body())),
            ("HEAD", "/disk-1/big.bin") => Some((200, "text/plain".to_owned(), Vec::new())),
            ("GET", "/disk-1/big.bin") => {
                Some((200, "application/octet-stream".to_owned(), vec![0u8; 10]))
            }
            _ => Some((404, "application/xml".to_owned(), Vec::new())),
        }
    })
    .await;
    let p = provider(&stub);
    // HEAD answers without content-length (0), so the size gate
    // is the post-read check here.
    let error = p
        .read_file("disk-1", "big.bin", Some(4), &signal())
        .await
        .unwrap_err();
    assert!(
        matches!(error, SandboxError::FileTooLarge { max_bytes: 4 }),
        "{error:?}"
    );
    let error = p
        .read_file("disk-1", "missing.bin", None, &signal())
        .await
        .unwrap_err();
    assert!(error.to_string().starts_with("ENOENT:"), "{error}");
}

#[tokio::test]
async fn archil_export_prunes_cache_dirs_and_reports_oversized() {
    let stub = start(|req: Recorded| {
        let path = req.path.split('?').next().unwrap_or("").to_owned();
        match (req.method.as_str(), path.as_str()) {
            ("GET", "/api/disks/disk-1") => Some(json_answer(200, disk_body())),
            ("GET", "/disk-1") => Some((
                200,
                "application/xml".to_owned(),
                "<ListBucketResult><IsTruncated>false</IsTruncated>\
                 <Contents><Key>keep.txt</Key><Size>2</Size></Contents>\
                 <Contents><Key>cache/CACHEDIR.TAG</Key><Size>40</Size></Contents>\
                 <Contents><Key>cache/junk.bin</Key><Size>3</Size></Contents>\
                 <Contents><Key>big.bin</Key><Size>99</Size></Contents>\
                 </ListBucketResult>"
                    .as_bytes()
                    .to_vec(),
            )),
            ("GET", "/disk-1/cache/CACHEDIR.TAG") => Some((
                200,
                "application/octet-stream".to_owned(),
                b"Signature: 8a477f597d28d172789f06886806bc55\nrest".to_vec(),
            )),
            ("GET", "/disk-1/keep.txt") => {
                Some((200, "application/octet-stream".to_owned(), b"ok".to_vec()))
            }
            ("GET", "/disk-1/big.bin") => {
                Some((200, "application/octet-stream".to_owned(), vec![1u8; 99]))
            }
            _ => Some((404, "application/xml".to_owned(), Vec::new())),
        }
    })
    .await;
    let p = provider(&stub);
    let outcome = p
        .export_files(
            "disk-1",
            &DiskExportOptions {
                max_file_bytes: Some(10),
                ..Default::default()
            },
            &signal(),
        )
        .await
        .unwrap();
    let paths: HashSet<&str> = outcome.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, HashSet::from(["keep.txt"]));
    assert_eq!(outcome.oversized, vec![99]);
}

#[tokio::test]
async fn archil_owned_disks_paged_and_filtered() {
    let stub = start(|req: Recorded| {
        if req.path.contains("cursor=next") {
            return Some(json_answer(
                200,
                json!({"data": [
                    {"id": "d3", "name": "rakazo-fedcba9876543210", "createdAt": "2026-01-02T00:00:00Z"},
                ]}),
            ));
        }
        Some(json_answer(
            200,
            json!({
                "data": [
                    {"id": "d1", "name": "rakazo-0123456789abcdef", "createdAt": "2026-01-01T00:00:00Z"},
                    {"id": "d2", "name": "rakazo-nothexsuffix00", "createdAt": "2026-01-01T00:00:00Z"},
                    {"id": "dx", "name": "other-0123456789abcdef", "createdAt": "2026-01-01T00:00:00Z"},
                ],
                "nextCursor": "next",
            }),
        ))
    })
    .await;
    let owned = provider(&stub)
        .list_owned_disk_ids(&signal())
        .await
        .unwrap();
    let ids: Vec<&str> = owned.iter().map(|d| d.disk_id.as_str()).collect();
    assert_eq!(ids, vec!["d1", "d3"]);
    assert!(owned[0].created_at_ms.is_some());
}
