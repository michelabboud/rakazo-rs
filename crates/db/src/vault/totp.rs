//! The RFC 6238 code an authenticator app shows (TS
//! `totp.ts`): HMAC over the time counter, truncated.

use hmac::{Hmac, Mac};
use rakazo_contracts::bots_secrets::{AuthenticatorAlgorithm, AuthenticatorKey};
use sha1::Sha1;
use sha2::{Sha256, Sha512};

const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn base32_bytes(secret: &str) -> Vec<u8> {
    // TS builds a bit string (`indexOf` zero-padded to 5
    // bits per char, -1 for a foreign char), then reads
    // whole bytes; leftover bits are dropped. A stored
    // key passed the contract's base32 rule, so the
    // foreign-char path is only here for exactness.
    let mut bits = String::new();
    for ch in secret.chars() {
        let index = BASE32
            .iter()
            .position(|&c| c as char == ch)
            .map_or(-1i64, |i| i as i64);
        let binary = if index < 0 {
            format!("-{:b}", -index)
        } else {
            format!("{index:b}")
        };
        bits.push_str(&format!("{binary:0>5}"));
    }
    bits.as_bytes()
        .chunks(8)
        .map(|chunk| {
            let text = std::str::from_utf8(chunk).unwrap_or_default();
            let digits: String = text.chars().take_while(|c| *c == '0' || *c == '1').collect();
            if digits.is_empty() {
                0
            } else {
                u8::try_from(u32::from_str_radix(&digits, 2).unwrap_or(0)).unwrap_or(0)
            }
        })
        .collect()
}

/// When the code this key shows at `now` gives way to its
/// next one (millis).
pub fn totp_code_end(key: &AuthenticatorKey, now_ms: i64) -> i64 {
    ((now_ms / 1000 / key.period) + 1) * key.period * 1000
}

/// The RFC 6238 code for this key at `now` (millis).
pub fn totp_code(key: &AuthenticatorKey, now_ms: i64) -> String {
    let counter = (now_ms / 1000 / key.period).to_be_bytes();
    let secret = base32_bytes(&key.secret);
    macro_rules! mac {
        ($digest:ty) => {{
            let mut state = <Hmac<$digest>>::new_from_slice(&secret).expect("hmac key");
            state.update(&counter);
            state.finalize().into_bytes().to_vec()
        }};
    }
    let mac: Vec<u8> = match key.algorithm {
        AuthenticatorAlgorithm::Sha1 => mac!(Sha1),
        AuthenticatorAlgorithm::Sha256 => mac!(Sha256),
        AuthenticatorAlgorithm::Sha512 => mac!(Sha512),
    };
    let offset = (mac[mac.len() - 1] & 0x0f) as usize;
    let code = (((mac[offset] as u32 & 0x7f) << 24)
        | ((mac[offset + 1] as u32) << 16)
        | ((mac[offset + 2] as u32) << 8)
        | (mac[offset + 3] as u32))
        % 10u32.pow(key.digits as u32);
    format!("{code:0width$}", width = key.digits as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rakazo_contracts::bots_secrets::authenticator_key;

    // RFC 6238 appendix B vectors (TS totp.test.ts).
    const DIGITS: &str = "GEZDGNBVGY3TQOJQ";
    const VECTORS: [(i64, [&str; 3]); 6] = [
        (59, ["94287082", "46119246", "90693936"]),
        (1111111109, ["07081804", "68084774", "25091201"]),
        (1111111111, ["14050471", "67062674", "99943326"]),
        (1234567890, ["89005924", "91819424", "93441116"]),
        (2000000000, ["69279037", "90698825", "38618901"]),
        (20000000000, ["65353130", "77737706", "47863826"]),
    ];

    #[test]
    fn rfc6238_vectors() {
        let seeds = [
            DIGITS.repeat(2),
            format!("{}{}", DIGITS.repeat(3), "GEZA"),
            format!("{}{}", DIGITS.repeat(6), "GEZDGNA"),
        ];
        let names = ["SHA1", "SHA256", "SHA512"];
        for (seconds, codes) in VECTORS {
            for (index, algorithm) in names.iter().enumerate() {
                let link = format!(
                    "otpauth://totp/Example:alice?secret={}&algorithm={}&digits=8",
                    seeds[index], algorithm
                );
                let key = authenticator_key(&link).expect("vector link parses");
                assert_eq!(totp_code(&key, seconds * 1000), codes[index], "{algorithm} at {seconds}");
            }
        }
    }

    #[test]
    fn pasted_key_six_digits() {
        let text = format!("{} ", "gezd gnbv gy3t qojq ".repeat(2)).trim().to_string();
        let key = authenticator_key(&text).expect("pasted key parses");
        assert_eq!(totp_code(&key, 59_000), "287082");
    }
}
