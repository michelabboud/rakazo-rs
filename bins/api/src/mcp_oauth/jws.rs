//! JWS verification over the algorithms the provider accepts
//! (CON-29 S6; library `A` signature checks). The key type must fit
//! the algorithm, RSA moduli run 2048–8192 bits, and EC signatures
//! arrive in the fixed `r || s` form JWS carries (converted to the
//! ASN.1 form `ring` verifies). ES512 is absent: `ring` has no
//! P-521 (see the plan's open points).

use base64::{Engine, engine::general_purpose::URL_SAFE};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JwsAlg {
    EdDsa,
    Es256,
    Es384,
    Rs256,
    Rs384,
    Rs512,
    Ps256,
    Ps384,
    Ps512,
}

impl JwsAlg {
    pub fn name(&self) -> &'static str {
        match self {
            Self::EdDsa => "EdDSA",
            Self::Es256 => "ES256",
            Self::Es384 => "ES384",
            Self::Rs256 => "RS256",
            Self::Rs384 => "RS384",
            Self::Rs512 => "RS512",
            Self::Ps256 => "PS256",
            Self::Ps384 => "PS384",
            Self::Ps512 => "PS512",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "EdDSA" => Self::EdDsa,
            "ES256" => Self::Es256,
            "ES384" => Self::Es384,
            "RS256" => Self::Rs256,
            "RS384" => Self::Rs384,
            "RS512" => Self::Rs512,
            "PS256" => Self::Ps256,
            "PS384" => Self::Ps384,
            "PS512" => Self::Ps512,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JwsError {
    /// The key does not fit the algorithm (type, curve, size, members).
    BadKey,
    /// The signature does not verify.
    BadSignature,
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    let mut padded = text.to_string();
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    URL_SAFE.decode(padded).ok()
}

fn jwk_member<'a>(jwk: &'a Value, name: &str) -> Option<&'a str> {
    jwk.get(name).and_then(Value::as_str)
}

fn jwk_bytes(jwk: &Value, name: &str) -> Option<Vec<u8>> {
    b64url_decode(jwk_member(jwk, name)?)
}

/// ASN.1 INTEGER for one EC component (minimal two's-complement).
fn der_integer(component: &[u8]) -> Vec<u8> {
    let mut body: &[u8] = component;
    while body.len() > 1 && body[0] == 0 {
        body = &body[1..];
    }
    let mut out = Vec::with_capacity(body.len() + 3);
    out.push(0x02);
    let wider = body.first().is_some_and(|byte| byte & 0x80 != 0);
    out.push((body.len() + usize::from(wider)) as u8);
    if wider {
        out.push(0x00);
    }
    out.extend_from_slice(body);
    out
}

/// Fixed `r || s` to the ASN.1 SEQUENCE `ring` verifies.
fn ec_signature_der(signature: &[u8], coordinate_len: usize) -> Option<Vec<u8>> {
    if signature.len() != coordinate_len * 2 {
        return None;
    }
    let (r, s) = signature.split_at(coordinate_len);
    let mut body = der_integer(r);
    body.extend(der_integer(s));
    let mut out = Vec::with_capacity(body.len() + 2);
    out.push(0x30);
    out.push(body.len() as u8);
    out.extend(body);
    Some(out)
}

fn modulus_bit_len(n: &[u8]) -> usize {
    let first = n.iter().position(|byte| *byte != 0);
    match first {
        None => 0,
        Some(index) => {
            let head = n[index];
            (n.len() - index - 1) * 8 + (8 - head.leading_zeros() as usize)
        }
    }
}

/// Verify `signature` over `signing_input` under `alg` with the public
/// key `jwk` (a JSON JWK value).
pub fn verify_jws(
    alg: JwsAlg,
    jwk: &Value,
    signing_input: &[u8],
    signature: &[u8],
) -> Result<(), JwsError> {
    // A key that names its own algorithm must name this one.
    if let Some(named) = jwk_member(jwk, "alg")
        && named != alg.name()
    {
        return Err(JwsError::BadKey);
    }
    let kty = jwk_member(jwk, "kty").ok_or(JwsError::BadKey)?;
    match alg {
        JwsAlg::EdDsa => {
            if kty != "OKP" || jwk_member(jwk, "crv") != Some("Ed25519") {
                return Err(JwsError::BadKey);
            }
            let x = jwk_bytes(jwk, "x").ok_or(JwsError::BadKey)?;
            if x.len() != 32 {
                return Err(JwsError::BadKey);
            }
            ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &x)
                .verify(signing_input, signature)
                .map_err(|_| JwsError::BadSignature)
        }
        JwsAlg::Es256 | JwsAlg::Es384 => {
            let (crv, coordinate_len, algorithm) = match alg {
                JwsAlg::Es256 => (
                    "P-256",
                    32,
                    &ring::signature::ECDSA_P256_SHA256_ASN1,
                ),
                _ => (
                    "P-384",
                    48,
                    &ring::signature::ECDSA_P384_SHA384_ASN1,
                ),
            };
            if kty != "EC" || jwk_member(jwk, "crv") != Some(crv) {
                return Err(JwsError::BadKey);
            }
            let x = jwk_bytes(jwk, "x").ok_or(JwsError::BadKey)?;
            let y = jwk_bytes(jwk, "y").ok_or(JwsError::BadKey)?;
            if x.len() != coordinate_len || y.len() != coordinate_len {
                return Err(JwsError::BadKey);
            }
            let der = ec_signature_der(signature, coordinate_len)
                .ok_or(JwsError::BadSignature)?;
            let mut point = Vec::with_capacity(1 + x.len() + y.len());
            point.push(0x04);
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            ring::signature::UnparsedPublicKey::new(algorithm, &point)
                .verify(signing_input, &der)
                .map_err(|_| JwsError::BadSignature)
        }
        JwsAlg::Rs256
        | JwsAlg::Rs384
        | JwsAlg::Rs512
        | JwsAlg::Ps256
        | JwsAlg::Ps384
        | JwsAlg::Ps512 => {
            if kty != "RSA" {
                return Err(JwsError::BadKey);
            }
            let n = jwk_bytes(jwk, "n").ok_or(JwsError::BadKey)?;
            let e = jwk_bytes(jwk, "e").ok_or(JwsError::BadKey)?;
            let bits = modulus_bit_len(&n);
            if !(2048..=8192).contains(&bits) {
                return Err(JwsError::BadKey);
            }
            let algorithm = match alg {
                    JwsAlg::Rs256 => &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                    JwsAlg::Rs384 => &ring::signature::RSA_PKCS1_2048_8192_SHA384,
                    JwsAlg::Rs512 => &ring::signature::RSA_PKCS1_2048_8192_SHA512,
                    JwsAlg::Ps256 => &ring::signature::RSA_PSS_2048_8192_SHA256,
                    JwsAlg::Ps384 => &ring::signature::RSA_PSS_2048_8192_SHA384,
                    _ => &ring::signature::RSA_PSS_2048_8192_SHA512,
                };
            ring::signature::RsaPublicKeyComponents { n: &n, e: &e }
                .verify(algorithm, signing_input, signature)
                .map_err(|_| JwsError::BadSignature)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MSG: &[u8] = b"eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";

    fn decode(text: &str) -> Vec<u8> {
        b64url_decode(text).expect("vector b64url")
    }

    fn tampered(signature: &[u8]) -> Vec<u8> {
        let mut copy = signature.to_vec();
        copy[0] ^= 0x01;
        copy
    }

    // Vectors produced by an independent implementation (Python
    // cryptography) over MSG, plus RFC 8032 test 1 for Ed25519.
    #[test]
    fn ed25519_rfc8032_vector() {
        let jwk = json!({
            "kty": "OKP", "crv": "Ed25519",
            "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo",
        });
        let sig = decode("5VZDAMNgrHKQhuLMgG6CioSHfx645dl02HPgZSJJAVVfuIIVkKM7rMYeOXAc-bRr0lv18FlbviRlUUFDjnoQCw");
        assert_eq!(verify_jws(JwsAlg::EdDsa, &jwk, b"", &sig), Ok(()));
        assert_eq!(
            verify_jws(JwsAlg::EdDsa, &jwk, b"", &tampered(&sig)),
            Err(JwsError::BadSignature)
        );
        assert_eq!(
            verify_jws(JwsAlg::Es256, &jwk, b"", &sig),
            Err(JwsError::BadKey)
        );
    }

    #[test]
    fn es256_vector() {
        let jwk = json!({
            "kty": "EC", "crv": "P-256",
            "x": "Rxw-dYxJBChbun5TEY7Q9SSt6wdX0lvS-Oew1236cUw",
            "y": "3VIPesqKi5F6zDf1HejwybvjrYWDgucC3CWhLQn3qFg",
        });
        let sig = decode("aBaiQxWrMJL9sGRG2FscJJhdPC37Adg64ZcNUwURZLExeRpFYtBvSnc1IRMB4oq6WIVkZ832-I28vTcRSlXLeQ");
        assert_eq!(sig.len(), 64);
        assert_eq!(verify_jws(JwsAlg::Es256, &jwk, MSG, &sig), Ok(()));
        assert_eq!(
            verify_jws(JwsAlg::Es256, &jwk, MSG, &tampered(&sig)),
            Err(JwsError::BadSignature)
        );
        // Short signature (not the fixed r || s form) is refused.
        assert_eq!(
            verify_jws(JwsAlg::Es256, &jwk, MSG, &sig[..63]),
            Err(JwsError::BadSignature)
        );
    }

    #[test]
    fn es384_vector() {
        let jwk = json!({
            "kty": "EC", "crv": "P-384",
            "x": "QN8CKOY-spXvb80XRFk-GxuOGz6uTChWkeAA_pf3Hc3b2fVAPXICPUqR-OsbEcao",
            "y": "WRSRdkA72Iac4RwVOEvM_21wwKXTwKUEQoKBw2d8onlsHBL5anz-1_PNkQjJIZqh",
        });
        let sig = decode("NZWb5cdd41giSHU_EvvwZiD077CDMa-MXCVnWW2WnT4RRDfkDk95wPytgZp2liNOnbwISCrWNlkbsT3M0CKa0TOrMa3BaUrLI-dZksyoMvdC5XMaYKAg6EQFBph4S7tC");
        assert_eq!(sig.len(), 96);
        assert_eq!(verify_jws(JwsAlg::Es384, &jwk, MSG, &sig), Ok(()));
        assert_eq!(
            verify_jws(JwsAlg::Es384, &jwk, MSG, &tampered(&sig)),
            Err(JwsError::BadSignature)
        );
        // An ES256 key under ES384 is the wrong curve.
        let wrong = json!({ "kty": "EC", "crv": "P-256", "x": "AA", "y": "AA" });
        assert_eq!(
            verify_jws(JwsAlg::Es384, &wrong, MSG, &sig),
            Err(JwsError::BadKey)
        );
    }

    const RSA_N: &str = "z2bn38ZtF8gPvAwL2YivK7z87O-KpbmmM6G5zZHCBWNwtCeu2H9CUYGXE2NxsTblpZOijJOmRYzhFL1n84Rn31uI_cf0AQNFdpEiEwb2x6jMn9Fi3cWJHWzEVD25juGUG3fHPFsRZX9G9aAXDMDgzNDaDXxm2uWPmUNajGFflVqH5Wv2cxwfDRq61mg2lbpe7pJ9rp45R2gattWtcNlyPAeGINajJm0HZLL1uQT4z141Xta2e5ezBr-SfpzbQgC8eGJZk7Savmqn1CJROQLW5VdcJVJtaqmmu39KWUEEWKnJ446cSS1JnC4PhJdpzzoLU5dZmfMxWK_wxLYT20bscw";

    #[test]
    fn rsa_vectors() {
        let jwk = json!({ "kty": "RSA", "n": RSA_N, "e": "AQAB" });
        let rs256 = decode("p6B8Lt5ixuGSylKaYYl9Ly9sWaYq2FB6IQfZOB77ceS50Og8QQCqerK6BwFp9aHe9AQl-XESEw4cFjp89imPmE1U2emzuXrhxl2_aLHj1ROJtTX6p2i-J6Nh9tZcZ-NY2OGb3tyiD5Pz_qKzq-H2nlulsBD5LKCt_zOFzik1bTwpJLEF7dy9q2hjFffeZD9ISfByeP-4WFx2Ljo9RbS1jBHz2JbaCOsDmXwYmqOU34G6PL3T4PSgaWEA3DWz26yAOEhVaTavkf2nImtMp4iEsEqO5AG2I0jvVjRhpywGf6bTfP6eoToqJSb1hGlLTuwflGAKVIp0TTzryvR5WhhnZQ");
        let rs512 = decode("WDd6j4LSTma0oB9y6fGBllpoo0PDcxcO4-VdEZz12cJszqQMyfhjTHjco3JAgzLqbQGkm5g9MoliehTw1t8IZ7KzdiaWZQcJUtlGdrEfes1YcJU2gXkcPwlr1uXKZe0jVTcDnmqLwzuYzCqkq-fZ11NRT8eCw6ZJNLaSobUZlp_I6cB-nkWSLfhK6mpkA57DeBNUMTuXb2F6vjd6DaPeNL6UUzpRWAZ8auElGJM2Bljc-9B1cWZfl4YoCNkDDrPFtgsbqK8JpkIisbLBPQNsQ77i1wIn9BUUHE5LAaY3LT_dt9g36jWCgB0SydxtqjuiceNMCEl8s1zuCWtWPOuaYw");
        let ps256 = decode("BjcFCSr7VooXigXRPGR9hgGubwk1hinJNUckPQGmSCUiyORRmJkHC7TMgJT4cRTn3aU9h0Fe0pjtv4b2GsCObkkHu1BsUOyxMwSLV7kTNLqAUhpDeXlWjT4_-J2jUj6e0P88-ilx2VMtDg8AQ8VigPtX_8QbJhZFuoVpvCBQixQxBAY-zsTGFuvocIXC9flw9bLLo7Vg_pEeC1OCiN1ml-kycGcHl2RSqdPxv4Xg1GANVxzpt8nxm3XiLhe9DfE96BSToS5VRRLHxPJojt2h2euURfp3Qom_WZo0QBGiKnJ_cPXOk2sYRfqm_F4LQsSWQOFO5iOujPyu7ll2-4gmlA");
        assert_eq!(verify_jws(JwsAlg::Rs256, &jwk, MSG, &rs256), Ok(()));
        assert_eq!(verify_jws(JwsAlg::Rs512, &jwk, MSG, &rs512), Ok(()));
        assert_eq!(verify_jws(JwsAlg::Ps256, &jwk, MSG, &ps256), Ok(()));
        assert_eq!(
            verify_jws(JwsAlg::Rs256, &jwk, MSG, &tampered(&rs256)),
            Err(JwsError::BadSignature)
        );
        // PSS signature does not verify as PKCS1v15.
        assert_eq!(
            verify_jws(JwsAlg::Rs256, &jwk, MSG, &ps256),
            Err(JwsError::BadSignature)
        );
    }

    #[test]
    fn key_alg_member_must_match() {
        let jwk = json!({
            "kty": "EC", "crv": "P-256", "alg": "RS256",
            "x": "Rxw-dYxJBChbun5TEY7Q9SSt6wdX0lvS-Oew1236cUw",
            "y": "3VIPesqKi5F6zDf1HejwybvjrYWDgucC3CWhLQn3qFg",
        });
        let sig = decode("aBaiQxWrMJL9sGRG2FscJJhdPC37Adg64ZcNUwURZLExeRpFYtBvSnc1IRMB4oq6WIVkZ832-I28vTcRSlXLeQ");
        assert_eq!(
            verify_jws(JwsAlg::Es256, &jwk, MSG, &sig),
            Err(JwsError::BadKey)
        );
    }
}
