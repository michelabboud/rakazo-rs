//! TS source: ~/projects/rakazo/packages/db/src/encryption/content-crypto.ts
//!
//! Independent known-vector interop tests. The ciphertexts below were NOT
//! produced by Rust. They were produced by a throwaway Node script
//! (`/tmp/rakazo-content-vector.mjs`, node v24.20.0) that reimplements the
//! TS `encryptText` directly on `node:crypto`:
//!
//! - algorithm `aes-256-gcm`, fresh-IV slot pinned for determinism
//! - key = bytes 0..32 (hex `000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f`)
//! - iv = bytes 0..12 (hex `000102030405060708090a0b`)
//! - keyId `key-1`, spaceId `space-1`
//! - location table `Message`, column `content`, rowId `row-1`, owner `thread-1`
//! - AAD = `rakazo/content/v1\0Message\0content\0row-1\0thread-1\0space-1`
//! - body = `iv(12) | ciphertext | tag(16)`, base64url without padding
//! - wire format `rkz1:key-1:<body>`
//!
//! Reproduce (script kept outside the repo; inline recipe above is canonical):
//! `node /tmp/rakazo-content-vector.mjs encrypt`
//! Reverse direction (Rust-sealed -> Node-opened):
//! `RAKAZO_VECTOR_EMIT=1 cargo test -p rakazo-auth --test content_crypto_vector emit_rust_ciphertext_for_node -- --nocapture`
//! then `node /tmp/rakazo-content-vector.mjs decrypt '<RUST_CIPHERTEXT value>'`.

use rakazo_auth::content_crypto::{ContentLocation, DataKey, open_text, seal_text};

fn vector_key() -> DataKey {
    DataKey {
        id: "key-1".into(),
        space_id: "space-1".into(),
        version: 1,
        key: (0u8..32).collect(),
    }
}

fn loc() -> ContentLocation {
    ContentLocation {
        table: "Message".into(),
        column: "content".into(),
        row_id: "row-1".into(),
        owner: "thread-1".into(),
    }
}

/// Fresh wave-10 vector, generated with node:crypto per content-crypto.ts
/// `encryptText` with different pinned inputs than the key-1 set above:
/// key = bytes 32..64, iv = `a0..ab`, keyId `key-2`, spaceId `space-9`,
/// location Credential/secret/row-9/user-9, plaintext `fresh wave vector ✓ 42`.
/// Regenerate: `node /tmp/rakazo-fresh-vector.mjs encrypt`.
const FRESH_NODE_VECTOR: &str =
    "rkz1:key-2:oKGio6SlpqeoqaqrGE7BR6z398vXTY3MQz4CyeNfI5uvlBIQm0J6Tp1F1x2EKe7EbqMmdw";

fn fresh_key() -> DataKey {
    DataKey {
        id: "key-2".into(),
        space_id: "space-9".into(),
        version: 1,
        key: (32u8..64).collect(),
    }
}

fn fresh_loc() -> ContentLocation {
    ContentLocation {
        table: "Credential".into(),
        column: "secret".into(),
        row_id: "row-9".into(),
        owner: "user-9".into(),
    }
}

const NODE_VECTOR_HELLO: &str = "rkz1:key-1:AAECAwQFBgcICQoLL2e6d6rFsHrmIO3kmPqMpaCFQ3fLlIJ_NvLzxA";
const NODE_VECTOR_UNICODE: &str =
    "rkz1:key-1:AAECAwQFBgcICQoLL8F_d6mK4vkR0rdvDEmdyD6M0l5DO3oeNnblLixiZVk4";
const NODE_VECTOR_EMPTY: &str = "rkz1:key-1:AAECAwQFBgcICQoLY4QtSTUbiEct_StMYhbxjQ";

#[test]
fn node_vectors_decrypt_in_rust() {
    let key = vector_key();
    assert_eq!(
        open_text(&key, &loc(), NODE_VECTOR_HELLO).unwrap(),
        "hello rakazo"
    );
    assert_eq!(
        open_text(&key, &loc(), NODE_VECTOR_UNICODE).unwrap(),
        "héllo ✓ 你好"
    );
    assert_eq!(open_text(&key, &loc(), NODE_VECTOR_EMPTY).unwrap(), "");
}

#[test]
fn fresh_node_vector_decrypts_in_rust() {
    assert_eq!(
        open_text(&fresh_key(), &fresh_loc(), FRESH_NODE_VECTOR).unwrap(),
        "fresh wave vector ✓ 42"
    );
    // Wrong space (AAD) and wrong key id refuse.
    let mut wrong_space = fresh_key();
    wrong_space.space_id = "space-1".into();
    assert!(open_text(&wrong_space, &fresh_loc(), FRESH_NODE_VECTOR).is_err());
    assert!(open_text(&vector_key(), &loc(), FRESH_NODE_VECTOR).is_err());
}

/// Reverse direction for the fresh params: with `RAKAZO_VECTOR_EMIT=1`,
/// prints `RUST_CIPHERTEXT=<value>` for `node /tmp/rakazo-fresh-vector.mjs
/// decrypt '<value>'` to open.
#[test]
fn emit_fresh_rust_ciphertext_for_node() {
    let plaintext = "fresh wave vector ✓ 42";
    let ct = seal_text(&fresh_key(), &fresh_loc(), plaintext);
    assert_eq!(
        open_text(&fresh_key(), &fresh_loc(), &ct).unwrap(),
        plaintext
    );
    if std::env::var_os("RAKAZO_VECTOR_EMIT").is_some() {
        println!("RUST_CIPHERTEXT={ct}");
    }
}

#[test]
fn node_vector_rejects_wrong_aad_key_and_tamper() {
    let key = vector_key();
    let mut wrong_column = loc();
    wrong_column.column = "body".into();
    assert!(open_text(&key, &wrong_column, NODE_VECTOR_HELLO).is_err());
    let mut wrong_table = loc();
    wrong_table.table = "Document".into();
    assert!(open_text(&key, &wrong_table, NODE_VECTOR_UNICODE).is_err());
    let mut wrong_key = vector_key();
    wrong_key.key[31] ^= 0x01;
    assert!(open_text(&wrong_key, &loc(), NODE_VECTOR_HELLO).is_err());
    let mut tampered = NODE_VECTOR_EMPTY.to_string();
    tampered.push('A');
    assert!(open_text(&key, &loc(), &tampered).is_err());
}

#[test]
fn rust_seal_uses_fresh_iv_and_round_trips() {
    let key = vector_key();
    let a = seal_text(&key, &loc(), "rust to node round-trip ✓");
    let b = seal_text(&key, &loc(), "rust to node round-trip ✓");
    assert!(a.starts_with("rkz1:key-1:"));
    assert_ne!(a, b, "each seal must use a fresh random IV");
    assert_eq!(
        open_text(&key, &loc(), &a).unwrap(),
        "rust to node round-trip ✓"
    );
    assert_eq!(
        open_text(&key, &loc(), &b).unwrap(),
        "rust to node round-trip ✓"
    );
}

/// With `RAKAZO_VECTOR_EMIT=1`, prints `RUST_CIPHERTEXT=<value>` so the Node
/// script can decrypt a Rust-produced ciphertext (reverse interop check).
/// Without the env var this is an ordinary round-trip assertion.
#[test]
fn emit_rust_ciphertext_for_node() {
    let key = vector_key();
    let plaintext = "rust to node round-trip ✓";
    let ct = seal_text(&key, &loc(), plaintext);
    assert_eq!(open_text(&key, &loc(), &ct).unwrap(), plaintext);
    if std::env::var_os("RAKAZO_VECTOR_EMIT").is_some() {
        println!("RUST_CIPHERTEXT={ct}");
    }
}
