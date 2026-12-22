#![allow(dead_code)]

//! MSG-29 acceptance: raw email reading and DKIM
//! checking against the recorded TypeScript oracle
//! outputs (postal-mime + mailauth through the real TS
//! `readInboundEmail`), with DNS answered by a loopback
//! fake server.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mail_auth::MessageAuthenticator;
use mail_auth::hickory_resolver::config::ResolverOpts;
use mail_auth::hickory_resolver::config::{ConnectionConfig, NameServerConfig, ResolverConfig};
use rakazo_adapters::inbound_email::read;

fn decode(b64: &str) -> Vec<u8> {
    STANDARD.decode(b64).expect("fixture base64")
}

// Signed with the oracle's test key; the TXT record is
// served by the fake DNS below.
const TXT: &str = "v=DKIM1; k=rsa; p=MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAzFAD2DzBnYbWwcuInWe/0wFd5NF8KP0dePw/0n1yupDh4aEP6pehvncwl0Cr5B6/xxG4vgtaZx9JcyAKXDkxxmy6xFfNAARoHvhfSQHCWfQn9/7lFbqm/cyoPgFqamaNaSNzWHwNpJWqJ9Gu46ZWEip2A3zsm/jJXDvJExl/Q30FHBFw4ZXQzyuPTAkhmxYbmJsdED+8sbCts8djwLZcf48gd+EyeQIec0dXQiH+RozpNmY7K1UOSvvx9iZYRA3CxXWUz3Es/Y/uD8JQ1GD2UhU8WORotbfdP3WxZ4Qucd9XP0JF/szzN9DU99JeAljHn4wSdg9YN0XkMsUSjvLdWQIDAQAB";
const SIGNED_PASS: &str = "REtJTS1TaWduYXR1cmU6IHY9MTsgYT1yc2Etc2hhMjU2OyBjPXJlbGF4ZWQvcmVsYXhlZDsgZD1leGFtcGxlLmNvbTsNCiBoPURhdGU6IFN1YmplY3Q6IFRvOiBGcm9tOyBxPWRucy90eHQ7IHM9dGVzdDE7IHQ9MTc5NzkxMTk2OTsNCiBiaD0xdzIzWUhxREN1NmdQOEZ0MzA5SEVhU0taQmZSUVFtZ0RpazB2YWcyd2RRPTsNCiBiPVdsejM5VlNBN2ZhOE1ZSit4c3pqeXF5MmlWb1dLNkRjdXoyUDR0Nm54dk9GRUZmdkZ0d3RmV0owMVFqNFhWejdIMzlVMnpyTlINCiBpWERjK2p1TmZJU3ZPb3J2VHpUYWJBU2I5Y2YrQlhTeWxEaTUyakV5L3JhR09EeUhYcEw0Z21UelpmUlFLWFJwRDkvU1dLam1jTkkNCiBLSTRHRzNmUFFNSG9LdTB1MnBzOGhaR3NIalJQNmw1b2EwWkhvbDMvVFVicFhKQXYxczdFWnlmSTljUFVJRjFtUldpQ3NFeWphczENCiBFVXJCL1JFUHhvRDl2SGJhM3dxNWxIQXlBc1hPcmprdDdrN1ZjVCthemxRdWgydVltYzV2eER2di8rZ1pUNHVLdThGcjlGTzlYOWMNCiAvTlRaMU9wblUvVTU3SHZkenZRMkRhUTg3OTgzYXdvYWlGdG92b2cyS0VBQT09DQpGcm9tOiBBbGljZSA8QWxpY2VARXhhbXBsZS5DT00+DQpUbzogQm9iIDxib2JAZXhhbXBsZS5uZXQ+DQpTdWJqZWN0OiBIaSB0aGVyZQ0KRGF0ZTogTW9uLCAxIEphbiAyMDI0IDEwOjAwOjAwICswMDAwDQpNZXNzYWdlLUlEOiA8bTFAZXhhbXBsZS5jb20+DQoNCkhlbGxvIHRoZXJlLgo=";
const SIGNED_LBODY: &str = "REtJTS1TaWduYXR1cmU6IHY9MTsgYT1yc2Etc2hhMjU2OyBjPXJlbGF4ZWQvcmVsYXhlZDsgZD1leGFtcGxlLmNvbTsNCiBoPURhdGU6IFN1YmplY3Q6IFRvOiBGcm9tOyBsPTU7IHE9ZG5zL3R4dDsgcz10ZXN0MTsgdD0xNzk3OTExOTcwOw0KIGJoPUdGK05zeUp4L2lYMVlhYjhrNHN1SmtNRzdEQk8ybEdBQjlGMlNDWTRHV2s9Ow0KIGI9QS8vUFgvTkRuOUszYWNtZndqaVB3UzlabDFSTlpqOEJBZ3REUGo2YmRWQk1lRy9jUnViVDhJcTR6ZElva1lXV2FPN0hSek5JMw0KIEg5TzlmTnhWSmU2OFlmTTkrcGJ4d1lZUDk2QzIvN1lidDF6blllK05CdU9vbGZzWjZJWld6bE5JbEJ3YU4vdGhFMVU3dVBmSjZlTw0KIDExZ2FZMnF0ajJ5aXRmUHpVdXdJNWpFakR4N1ZaL2NzY3V2QVJFTjcyUitiUW9sTy9nSXI3OUlwSGpTNzBvSDVrdDBwaW9YdTl4SQ0KIGJNWGZCTHlSMjJ5dFZQU3dvdDhlRThpUkF5SkZUcGtzUFI5YjkxZlhuaktDbVBsRlo3R3VjUHNxMHMyVDJtMjBRajNhNm1BdE51eQ0KIHlxUzJ2RW4yV01nbk9Pa2lVZURTNHlTSnFDUEl2TnFSVmUzbkRncWFZRHVnPT0NCkZyb206IEFsaWNlIDxBbGljZUBFeGFtcGxlLkNPTT4NClRvOiBCb2IgPGJvYkBleGFtcGxlLm5ldD4NClN1YmplY3Q6IEhpIHRoZXJlDQpEYXRlOiBNb24sIDEgSmFuIDIwMjQgMTA6MDA6MDAgKzAwMDANCk1lc3NhZ2UtSUQ6IDxtMUBleGFtcGxlLmNvbT4NCg0KSGVsbG8gdGhlcmUuCg==";
const SIGNED_EXPIRED: &str = "REtJTS1TaWduYXR1cmU6IHY9MTsgYT1yc2Etc2hhMjU2OyBjPXJlbGF4ZWQvcmVsYXhlZDsgZD1leGFtcGxlLmNvbTsNCiBoPURhdGU6IFN1YmplY3Q6IFRvOiBGcm9tOyBxPWRucy90eHQ7IHM9dGVzdDE7IHQ9MTc5NzkxMTk3MDsgeD0xNzk3OTExOTEwOw0KIGJoPTF3MjNZSHFEQ3U2Z1A4RnQzMDlIRWFTS1pCZlJRUW1nRGlrMHZhZzJ3ZFE9Ow0KIGI9Q1VsZTMvckNvVklINE9nOW56c3JLTDNBQXF6NFE3WUVtN013cGh1dFhqenhtc1E5TFpVWUl1a1Q0K1VHUmZhNDFkRThkYjI5NA0KIGJHZnArcHh6dnJKWUQzYzVzUGdlRWg4ZVpKV1VlQmpYeUlOck5OMkEzelhkUTZPV3Mxa2NzaHd2TjZBVlFyMDFhN1lUOGtnY0phRw0KIG1tUFRCdStQNThHNlMyNUhDdkFxc3RZTmRtUzNLNFc1MzNNUWRweGVTakRlZGZuR1pZa3JBa2JTUlBnQTVHbWQrZHhPa1dXZEJIQw0KIDVkakxPWi83VW5XRFhPb0pnQTUrZGpOdDZPRm9mNTlXN21tdlQzYjVVTzh4ci9RUnNrVlNxLy95c2I2WW1Dd3FoSlJ4TUlJZTUwOA0KIEVyZURvb2pwV3dUZEIyQjRNMEpQUkRRd0hocmtxWUJsR2hQOXBrTkNwZkFBPT0NCkZyb206IEFsaWNlIDxBbGljZUBFeGFtcGxlLkNPTT4NClRvOiBCb2IgPGJvYkBleGFtcGxlLm5ldD4NClN1YmplY3Q6IEhpIHRoZXJlDQpEYXRlOiBNb24sIDEgSmFuIDIwMjQgMTA6MDA6MDAgKzAwMDANCk1lc3NhZ2UtSUQ6IDxtMUBleGFtcGxlLmNvbT4NCg0KSGVsbG8gdGhlcmUuCg==";
const UNSIGNED: &str = "RnJvbTogQWxpY2UgPEFsaWNlQEV4YW1wbGUuQ09NPg0KVG86IEJvYiA8Ym9iQGV4YW1wbGUubmV0Pg0KU3ViamVjdDogSGkgdGhlcmUNCkRhdGU6IE1vbiwgMSBKYW4gMjAyNCAxMDowMDowMCArMDAwMA0KTWVzc2FnZS1JRDogPG0xQGV4YW1wbGUuY29tPg0KDQpIZWxsbyB0aGVyZS4K";
const HTML: &str = "RnJvbTogQWxpY2UgPGFsaWNlQGV4YW1wbGUuY29tPg0KVG86IGJvYkBleGFtcGxlLm5ldA0KU3ViamVjdDogSFRNTA0KTUlNRS1WZXJzaW9uOiAxLjANCkNvbnRlbnQtVHlwZTogbXVsdGlwYXJ0L2FsdGVybmF0aXZlOyBib3VuZGFyeT1iMQ0KDQotLWIxDQpDb250ZW50LVR5cGU6IHRleHQvcGxhaW47IGNoYXJzZXQ9dXRmLTgNCg0KUGxhaW4gd29yZHMgaGVyZS4NCi0tYjENCkNvbnRlbnQtVHlwZTogdGV4dC9odG1sOyBjaGFyc2V0PXV0Zi04DQoNCjxodG1sPjxib2R5PjxwPkhlbGxvIDxiPmh0bWw8L2I+IHdvcmxkPC9wPjxkaXYgY2xhc3M9ImdtYWlsX3NpZ25hdHVyZSI+aGlkZGVuIHNpZzwvZGl2PjxwIHN0eWxlPSJkaXNwbGF5Om5vbmUiPnNlY3JldDwvcD48cD48YSBocmVmPSJodHRwczovL2V4YW1wbGUuY29tL3giPmxpbms8L2E+PC9wPjwvYm9keT48L2h0bWw+DQotLWIxLS0NCg==";
const ATTACHMENT: &str = "RnJvbTogQWxpY2UgPGFsaWNlQGV4YW1wbGUuY29tPg0KVG86IGJvYkBleGFtcGxlLm5ldA0KU3ViamVjdDogQVRUDQpNSU1FLVZlcnNpb246IDEuMA0KQ29udGVudC1UeXBlOiBtdWx0aXBhcnQvbWl4ZWQ7IGJvdW5kYXJ5PWIyDQoNCi0tYjINCkNvbnRlbnQtVHlwZTogdGV4dC9wbGFpbg0KDQpTZWUgYXR0YWNoZWQuDQotLWIyDQpDb250ZW50LVR5cGU6IGFwcGxpY2F0aW9uL3BkZjsgbmFtZT0iZG9jLnBkZiINCkNvbnRlbnQtVHJhbnNmZXItRW5jb2Rpbmc6IGJhc2U2NA0KQ29udGVudC1EaXNwb3NpdGlvbjogYXR0YWNobWVudDsgZmlsZW5hbWU9ImRvYy5wZGYiDQoNClptbHNaUzFpZVhSbGN3PT0NCi0tYjItLQ0K";
const BROKEN: &str = "RnJvbTogQWxpY2UgPGFsaWNlQGV4YW1wbGUuY29tPg0KVG86IGJvYkBleGFtcGxlLm5ldA0KU3ViamVjdDogQlJPS0VODQpNSU1FLVZlcnNpb246IDEuMA0KQ29udGVudC1UeXBlOiBtdWx0aXBhcnQvbWl4ZWQ7IGJvdW5kYXJ5PWIzDQoNCi0tYjMNCkNvbnRlbnQtVHlwZTogYXBwbGljYXRpb24vb2N0ZXQtc3RyZWFtDQpDb250ZW50LVRyYW5zZmVyLUVuY29kaW5nOiBiYXNlNjQNCg0KISEhbm90LWJhc2U2NCEhIQ0KLS1iMy0tDQo=";
const GROUP_FROM: &str = "RnJvbTogVGVhbTogYWxpY2VAZXhhbXBsZS5jb20sIGJvYkBleGFtcGxlLmNvbTsNClRvOiBib3RAZXhhbXBsZS5uZXQNClN1YmplY3Q6IEcNCg0KYm9keQ0K";
const LAX_FROM: &str = "RnJvbTogQWxpY2UgYWxpY2VAZXhhbXBsZS5jb20NClRvOiBib3RAZXhhbXBsZS5uZXQNClN1YmplY3Q6IEwNCg0KYm9keQ0K";
const AUTO: &str = "RnJvbTogTWFpbGVyLURhZW1vbiA8bWFpbGVyQGV4YW1wbGUuY29tPg0KVG86IGJvdEBleGFtcGxlLm5ldA0KU3ViamVjdDogYm91bmNlDQpBdXRvLVN1Ym1pdHRlZDogYXV0by1yZXBsaWVkDQoNCm91dCBvZiBvZmZpY2UNCg==";

struct FakeDns {
    port: u16,
    handle: tokio::task::JoinHandle<()>,
}

async fn start_fake_dns() -> FakeDns {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let txt = TXT.to_owned();
    let handle = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            let Ok((len, peer)) = socket.recv_from(&mut buf).await else {
                return;
            };
            let response = answer(&buf[..len], &txt);
            let _ = socket.send_to(&response, peer).await;
        }
    });
    FakeDns { port, handle }
}

fn parse_name(query: &[u8], offset: usize) -> (String, usize) {
    let mut name = String::new();
    let mut i = offset;
    loop {
        let len = query.get(i).copied().unwrap_or(0) as usize;
        if len == 0 {
            return (name.trim_end_matches('.').to_owned(), i + 1);
        }
        i += 1;
        let label = String::from_utf8_lossy(&query[i..i + len]);
        name.push_str(&label);
        name.push('.');
        i += len;
    }
}

fn answer(query: &[u8], txt: &str) -> Vec<u8> {
    let id = [query[0], query[1]];
    let (name, after_name) = parse_name(query, 12);
    let mut response = Vec::new();
    let servfail = name.to_ascii_lowercase().contains("servfail");
    let found = name.eq_ignore_ascii_case("test1._domainkey.example.com");
    let rcode: u8 = if servfail {
        2
    } else if found {
        0
    } else {
        3
    };
    response.extend_from_slice(&id);
    response.extend_from_slice(&[0x85, rcode]);
    response.extend_from_slice(&1u16.to_be_bytes());
    response.extend_from_slice(&u16::to_be_bytes(if found { 1 } else { 0 }));
    response.extend_from_slice(&[0, 0, 0, 0]);
    response.extend_from_slice(&query[12..after_name + 4]);
    if found {
        response.extend_from_slice(&[0xC0, 0x0C]);
        response.extend_from_slice(&16u16.to_be_bytes());
        response.extend_from_slice(&1u16.to_be_bytes());
        response.extend_from_slice(&60u32.to_be_bytes());
        let mut rdata = Vec::new();
        for chunk in txt.as_bytes().chunks(255) {
            rdata.push(chunk.len() as u8);
            rdata.extend_from_slice(chunk);
        }
        response.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        response.extend_from_slice(&rdata);
    }
    response
}

fn authenticator(port: u16) -> MessageAuthenticator {
    let mut config = ResolverConfig::default();
    let mut connection = ConnectionConfig::udp();
    connection.port = port;
    config.add_name_server(NameServerConfig::new(
        std::net::IpAddr::from([127, 0, 0, 1]),
        false,
        vec![connection],
    ));
    MessageAuthenticator::new(config, ResolverOpts::default()).expect("authenticator builds")
}

async fn reader() -> (FakeDns, MessageAuthenticator) {
    let dns = start_fake_dns().await;
    let auth = authenticator(dns.port);
    (dns, auth)
}

#[tokio::test]
async fn signed_pass_matches_ts() {
    let (_dns, auth) = reader().await;
    let email = read(&auth, &decode(SIGNED_PASS)).await.expect("reads");
    assert!(email.authenticated);
    assert!(email.sender_authenticated);
    assert_eq!(email.unauthenticated_reason, None);
    assert!(!email.temporary_failure);
    let from = email.from.expect("sender");
    assert_eq!(from.address, "alice@example.com");
    assert_eq!(from.name, "Alice");
    assert_eq!(
        email.key,
        "dkim:dbc27128deb65ea937e11ea35e9cba8a9727a9835090824661e14e4c61e9fe00"
    );
    assert_eq!(email.subject, "Hi there");
    assert_eq!(email.date.as_deref(), Some("2024-01-01T10:00:00.000Z"));
    assert_eq!(email.text, "Hello there.");
    assert_eq!(email.whole_text, "Hello there.");
    assert_eq!(email.model_text, "Hello there.");
    assert_eq!(email.message_id.as_deref(), Some("<m1@example.com>"));
    assert_eq!(email.to, ["bob@example.net"]);
    assert!(email.cc.is_empty() && email.attachments.is_empty());
}

#[tokio::test]
async fn unsigned_and_tampered_match_ts() {
    let (_dns, auth) = reader().await;
    let email = read(&auth, &decode(UNSIGNED)).await.expect("reads");
    assert!(!email.authenticated && !email.sender_authenticated);
    assert_eq!(
        email.unauthenticated_reason.as_deref(),
        Some("no valid signature from the sender's domain")
    );
    assert_eq!(email.from.expect("sender").address, "alice@example.com");
    assert_eq!(
        email.key,
        "sha256:ujV8nTFf-F8CHptqYbaoS76MWRC5mhKkHgUKEDErzdI"
    );

    let mut tampered = decode(SIGNED_PASS);
    let text = String::from_utf8_lossy(&tampered).replace("Hello there.", "Hello THRE!");
    tampered = text.into_bytes();
    let email = read(&auth, &tampered).await.expect("reads");
    assert!(!email.authenticated);
    assert_eq!(
        email.key,
        "sha256:Yu5NNXYVTU8PkA2cNJS5of_6rqRNgD151JkXCnjQI6E"
    );
}

#[tokio::test]
async fn lbody_and_expired_do_not_count() {
    let (_dns, auth) = reader().await;
    for fixture in [SIGNED_LBODY, SIGNED_EXPIRED] {
        let email = read(&auth, &decode(fixture)).await.expect("reads");
        assert!(!email.authenticated);
        assert!(!email.sender_authenticated);
        assert_eq!(
            email.unauthenticated_reason.as_deref(),
            Some("no valid signature from the sender's domain")
        );
    }
}

#[tokio::test]
async fn html_hidden_and_signature_omitted() {
    let (_dns, auth) = reader().await;
    let email = read(&auth, &decode(HTML)).await.expect("reads");
    assert_eq!(
        email.whole_text,
        "Hello html world\nhidden sig\nlink (https://example.com/x)"
    );
    assert_eq!(
        email.model_text,
        "Hello html world\nlink (https://example.com/x)"
    );
    assert_eq!(email.previous_text.as_deref(), Some("Plain words here."));
    assert!(
        !email.whole_text.contains("secret"),
        "hidden text stays out"
    );
}

#[tokio::test]
async fn attachment_and_broken_base64() {
    let (_dns, auth) = reader().await;
    let email = read(&auth, &decode(ATTACHMENT)).await.expect("reads");
    assert_eq!(email.attachments.len(), 1);
    let file = &email.attachments[0];
    assert_eq!(file.name, "doc.pdf");
    assert_eq!(file.mime_type, "application/pdf");
    assert_eq!(file.bytes, b"file-bytes");
    assert!(!file.inline);

    let email = read(&auth, &decode(BROKEN)).await.expect("reads");
    assert_eq!(email.attachments.len(), 1);
    assert_eq!(
        email.attachments[0].bytes,
        STANDARD.decode("notbase6").unwrap()
    );
}

#[tokio::test]
async fn group_and_lax_from_have_no_sender() {
    let (_dns, auth) = reader().await;
    for fixture in [GROUP_FROM, LAX_FROM] {
        let email = read(&auth, &decode(fixture)).await.expect("reads");
        assert!(email.from.is_none());
        assert_eq!(
            email.unauthenticated_reason.as_deref(),
            Some("no single valid From")
        );
    }
}

#[tokio::test]
async fn automation_flags() {
    let (_dns, auth) = reader().await;
    let email = read(&auth, &decode(AUTO)).await.expect("reads");
    assert!(email.automated);
    assert!(!email.auto_generated);
    let generated = b"From: Mailer-Daemon <mailer@example.com>\r\nTo: bot@example.net\r\nSubject: x\r\nAuto-Submitted: auto-generated\r\n\r\nbody\r\n";
    let email = read(&auth, generated).await.expect("reads");
    assert!(!email.automated && email.auto_generated);
    let no = b"From: Alice <alice@example.com>\r\nTo: bot@example.net\r\nSubject: x\r\nAuto-Submitted: auto-replied; x=1\r\nAuto-Submitted: no\r\n\r\nbody\r\n";
    let email = read(&auth, no).await.expect("reads");
    assert!(email.automated, "an extra 'no' cannot hide an auto-reply");
}

fn nest(levels: usize) -> String {
    let mut body = format!("--B{levels}\r\nContent-Type: text/plain\r\n\r\nleaf\r\n--B{levels}--");
    for i in (1..levels).rev() {
        body = format!(
            "--B{i}\r\nContent-Type: multipart/mixed; boundary=B{}\r\n\r\n{body}\r\n--B{i}--",
            i + 1
        );
    }
    format!(
        "From: a@example.com\r\nTo: b@example.net\r\nSubject: deep\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=B1\r\n\r\n{body}\r\n"
    )
}

#[tokio::test]
async fn limits_parts_depth_and_signatures() {
    let (_dns, auth) = reader().await;
    let mut many = String::from(
        "From: a@example.com\r\nTo: b@example.net\r\nSubject: m\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=bm\r\n\r\n",
    );
    for i in 0..200 {
        many.push_str(&format!(
            "--bm\r\nContent-Type: text/plain\r\n\r\npart {i}\r\n"
        ));
    }
    many.push_str("--bm--\r\n");
    assert!(
        read(&auth, many.as_bytes()).await.is_err(),
        "201 parts unreadable"
    );

    assert!(
        read(&auth, nest(21).as_bytes()).await.is_err(),
        "depth 21 unreadable"
    );
    let ok = read(&auth, nest(20).as_bytes())
        .await
        .expect("depth 20 reads");
    assert_eq!(ok.text, "leaf");

    let mut six =
        String::from("From: Alice <alice@example.com>\r\nTo: bob@example.net\r\nSubject: s\r\n");
    for i in 0..6 {
        six.push_str(&format!(
            "DKIM-Signature: v=1; a=rsa-sha256; d=example.com; s=x{i}; b=AAAA\r\n"
        ));
    }
    six.push_str("\r\nbody\r\n");
    let email = read(&auth, six.as_bytes()).await.expect("reads");
    assert!(!email.authenticated);
    assert_eq!(
        email.unauthenticated_reason.as_deref(),
        Some("too many signatures")
    );
    assert_eq!(email.from.expect("sender").address, "alice@example.com");
}

#[tokio::test]
async fn references_deduped_and_capped() {
    let (_dns, auth) = reader().await;
    let refs: Vec<String> = (0..25).map(|i| format!("<r{i}@example.com>")).collect();
    let raw = format!(
        "From: Alice <alice@example.com>\r\nTo: bob@example.net\r\nSubject: t\r\nMessage-ID: <m@example.com>\r\nReferences: {}\r\nIn-Reply-To: <r24@example.com>\r\n\r\nbody\r\n",
        refs.join(" ")
    );
    let email = read(&auth, raw.as_bytes()).await.expect("reads");
    assert_eq!(email.message_id.as_deref(), Some("<m@example.com>"));
    assert_eq!(email.references.len(), 20);
    assert_eq!(email.references.first().unwrap(), "<r5@example.com>");
    assert_eq!(email.references.last().unwrap(), "<r24@example.com>");
}
