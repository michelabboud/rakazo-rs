//! The deterministic offline wallet (BIL-16 E1-E3):
//! sign-in completes on the first poll, a purchase
//! starts pending and reads back approved (denied
//! above `EMULATOR_DENY_ABOVE`). State lives in the
//! ids and tokens, so two processes agree without
//! sharing memory; only revocation and the
//! not-yet-read state are per process. HTTP payments
//! are refused until BIL-18 adds the challenge
//! reader. TS root:
//! `packages/adapters/src/payments/
//! payment-wallet-emulator.ts`.

use std::collections::HashSet;
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};

use rakazo_core::payment_wallet::{
    BillingAddress, CardSecret, CardSummary, ConnectResult, ConnectStart, HttpPaymentAuthorization,
    HttpPaymentChallenge, PurchaseCredential, PurchaseCredentialKind, PurchaseRequest,
    PurchaseSnapshot, PurchaseStatus, WalletCredential, WalletError, WalletFuture, WalletProvider,
};

/// Purchases above this many minor units are denied,
/// so callers can drive both outcomes.
pub const EMULATOR_DENY_ABOVE: i64 = 100_000;

const TOKEN_PREFIX: &str = "emulator_token_";
const PURCHASE_PREFIX: &str = "emulator_purchase_";
const CREDENTIALS: &[PurchaseCredentialKind] = &[
    PurchaseCredentialKind::Card,
    PurchaseCredentialKind::PayToken,
    PurchaseCredentialKind::HttpPayment,
];

fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("system random");
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8],
        bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

fn issue_token() -> WalletCredential {
    WalletCredential {
        secret: format!("{TOKEN_PREFIX}{}", random_uuid()),
        refresh_at: Some(Utc::now() + Duration::hours(1)),
    }
}

/// The offline emulator provider. One instance per
/// process, as in TS.
#[derive(Default)]
pub struct EmulatorWalletProvider {
    revoked: Mutex<HashSet<String>>,
    unread: Mutex<HashSet<String>>,
}

impl EmulatorWalletProvider {
    pub fn new() -> Self {
        Self::default()
    }

    fn check(&self, credential: &WalletCredential) -> Result<(), WalletError> {
        let revoked = self.revoked.lock().unwrap();
        if !credential.secret.starts_with(TOKEN_PREFIX) || revoked.contains(&credential.secret) {
            return Err(WalletError::Disconnected);
        }
        Ok(())
    }

    fn approved(
        &self,
        credential: &WalletCredential,
        id: &str,
        kind: PurchaseCredentialKind,
    ) -> Result<String, WalletError> {
        self.check(credential)?;
        let purchase = purchase_of(id)?;
        let unread = self.unread.lock().unwrap();
        if purchase.amount > EMULATOR_DENY_ABOVE || unread.contains(id) || purchase.kind != kind {
            return Err(WalletError::Rejected(
                "The purchase is not approved.".to_owned(),
            ));
        }
        Ok(purchase.key)
    }
}

struct PurchaseParts {
    amount: i64,
    key: String,
    kind: PurchaseCredentialKind,
}

fn purchase_of(id: &str) -> Result<PurchaseParts, WalletError> {
    let not_found = || WalletError::Rejected("The purchase was not found.".to_owned());
    let rest = id.strip_prefix(PURCHASE_PREFIX).ok_or_else(not_found)?;
    let (amount_text, rest) = rest.split_once('_').ok_or_else(not_found)?;
    if amount_text.is_empty() || !amount_text.chars().all(|c| c.is_ascii_digit()) {
        return Err(not_found());
    }
    let amount: i64 = amount_text.parse().map_err(|_| not_found())?;
    let (key, kind) = if let Some(stripped) = rest.strip_suffix("_pay_token") {
        (stripped, PurchaseCredentialKind::PayToken)
    } else if let Some(stripped) = rest.strip_suffix("_http_payment") {
        (stripped, PurchaseCredentialKind::HttpPayment)
    } else {
        (rest, PurchaseCredentialKind::Card)
    };
    if key.len() != 16 || !key.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) {
        return Err(not_found());
    }
    Ok(PurchaseParts {
        amount,
        key: key.to_owned(),
        kind,
    })
}

impl WalletProvider for EmulatorWalletProvider {
    fn id(&self) -> &str {
        "emulator"
    }

    fn display_name(&self) -> &str {
        "Emulator Wallet"
    }

    fn offline(&self) -> bool {
        true
    }

    fn credentials(&self) -> &[PurchaseCredentialKind] {
        CREDENTIALS
    }

    fn begin_connect<'a>(&'a self, _client_name: &'a str) -> WalletFuture<'a, ConnectStart> {
        Box::pin(async {
            let code = random_uuid();
            Ok(ConnectStart {
                state: code.clone(),
                verification_url: format!("https://wallet.emulator.invalid/connect/{code}"),
                user_code: "EMUL-ATOR".to_owned(),
                expires_at: Utc::now() + Duration::minutes(15),
                interval_ms: 1000,
            })
        })
    }

    fn poll_connect<'a>(&'a self, _state: &'a str) -> WalletFuture<'a, ConnectResult> {
        Box::pin(async { Ok(ConnectResult::Connected { credential: issue_token() }) })
    }

    fn refresh<'a>(
        &'a self,
        credential: &'a WalletCredential,
    ) -> WalletFuture<'a, WalletCredential> {
        Box::pin(async move {
            self.check(credential)?;
            self.revoked.lock().unwrap().insert(credential.secret.clone());
            Ok(issue_token())
        })
    }

    fn disconnect<'a>(&'a self, credential: &'a WalletCredential) -> WalletFuture<'a, ()> {
        Box::pin(async move {
            self.revoked.lock().unwrap().insert(credential.secret.clone());
            Ok(())
        })
    }

    fn create_purchase<'a>(
        &'a self,
        credential: &'a WalletCredential,
        request: &'a PurchaseRequest,
    ) -> WalletFuture<'a, PurchaseSnapshot> {
        Box::pin(async move {
            self.check(credential)?;
            let kind = request.credential.kind();
            if kind == PurchaseCredentialKind::HttpPayment {
                let PurchaseCredential::HttpPayment { challenge } = &request.credential else {
                    unreachable!("kind checked above");
                };
                if parse_mpp_test(challenge).is_none() {
                    return Err(WalletError::Rejected(
                        "The payment request could not be read.".to_owned(),
                    ));
                }
            }
            let digest = Sha256::digest(request.idempotency_key.as_bytes());
            let key: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
            let id = if kind == PurchaseCredentialKind::Card {
                format!("{PURCHASE_PREFIX}{}_{key}", request.amount)
            } else {
                format!("{PURCHASE_PREFIX}{}_{key}_{}", request.amount, kind.as_str())
            };
            self.unread.lock().unwrap().insert(id.clone());
            Ok(PurchaseSnapshot {
                id: id.clone(),
                status: PurchaseStatus::PendingApproval,
                approval_url: Some(format!(
                    "https://wallet.emulator.invalid/approve/{id}"
                )),
                card: None,
            })
        })
    }

    fn get_purchase<'a>(
        &'a self,
        credential: &'a WalletCredential,
        id: &'a str,
    ) -> WalletFuture<'a, PurchaseSnapshot> {
        Box::pin(async move {
            self.check(credential)?;
            let purchase = purchase_of(id)?;
            self.unread.lock().unwrap().remove(id);
            if purchase.amount > EMULATOR_DENY_ABOVE {
                return Ok(PurchaseSnapshot {
                    id: id.to_owned(),
                    status: PurchaseStatus::Denied,
                    approval_url: None,
                    card: None,
                });
            }
            if purchase.kind != PurchaseCredentialKind::Card {
                return Ok(PurchaseSnapshot {
                    id: id.to_owned(),
                    status: PurchaseStatus::Approved,
                    approval_url: None,
                    card: None,
                });
            }
            Ok(PurchaseSnapshot {
                id: id.to_owned(),
                status: PurchaseStatus::Approved,
                approval_url: None,
                card: Some(CardSummary {
                    brand: "visa".to_owned(),
                    last4: "4242".to_owned(),
                    exp_month: 12,
                    exp_year: 2034,
                    billing_address: Some(BillingAddress {
                        name: "Test User".to_owned(),
                        line1: "1 Test Street".to_owned(),
                        line2: None,
                        city: None,
                        state: None,
                        postal_code: None,
                        country: "US".to_owned(),
                    }),
                }),
            })
        })
    }

    fn reveal_card<'a>(
        &'a self,
        credential: &'a WalletCredential,
        id: &'a str,
    ) -> WalletFuture<'a, CardSecret> {
        Box::pin(async move {
            self.approved(credential, id, PurchaseCredentialKind::Card)?;
            Ok(CardSecret {
                number: "4242424242424242".to_owned(),
                cvc: Some("123".to_owned()),
            })
        })
    }

    fn reveal_pay_token<'a>(
        &'a self,
        credential: &'a WalletCredential,
        id: &'a str,
    ) -> WalletFuture<'a, String> {
        Box::pin(async move {
            let key = self.approved(credential, id, PurchaseCredentialKind::PayToken)?;
            Ok(format!("emulator_pay_token_{key}"))
        })
    }

    fn read_http_payment_challenge<'a>(
        &'a self,
        www_authenticate: &'a str,
    ) -> WalletFuture<'a, Option<HttpPaymentChallenge>> {
        Box::pin(async move {
            Ok(parse_mpp_test(www_authenticate).map(|(amount, currency)| {
                HttpPaymentChallenge {
                    challenge: www_authenticate.to_owned(),
                    amount,
                    currency,
                }
            }))
        })
    }

    fn authorize_http_payment<'a>(
        &'a self,
        credential: &'a WalletCredential,
        id: &'a str,
        approved: &'a str,
        www_authenticate: &'a str,
    ) -> WalletFuture<'a, HttpPaymentAuthorization> {
        Box::pin(async move {
            self.approved(credential, id, PurchaseCredentialKind::HttpPayment)?;
            // The server's new ask must be the approved
            // payment: same amount and currency.
            if parse_mpp_test(approved) != parse_mpp_test(www_authenticate)
                || parse_mpp_test(www_authenticate).is_none()
            {
                return Err(WalletError::Rejected(
                    "The amount must match the payment request.".to_owned(),
                ));
            }
            let proof = format!("MppTest proof={www_authenticate}");
            Ok(HttpPaymentAuthorization {
                headers: vec![("authorization".to_owned(), proof.clone())],
                secrets: vec![proof],
            })
        })
    }
}

/// The emulator's private payment-request format
/// (until the live `link` reader is planned):
/// `MppTest amount=<minor> currency=<code>`.
pub fn parse_mpp_test(header: &str) -> Option<(i64, String)> {
    let rest = header.trim().strip_prefix("MppTest")?;
    let mut amount: Option<i64> = None;
    let mut currency: Option<String> = None;
    for part in rest.split_whitespace() {
        if let Some(value) = part.strip_prefix("amount=") {
            amount = value.parse().ok();
        } else if let Some(value) = part.strip_prefix("currency=") {
            currency = Some(value.to_lowercase());
        }
    }
    match (amount, currency) {
        (Some(amount), Some(currency)) if amount > 0 && currency.len() == 3 => {
            Some((amount, currency))
        }
        _ => None,
    }
}

/// The expiry a fresh emulator sign-in carries
/// (what `begin_connect` stamps).
pub fn emulator_expires_at(now: DateTime<Utc>) -> DateTime<Utc> {
    now + Duration::minutes(15)
}
