//! BIL-16 conformance: the emulator provider against
//! the contract (E1-E3) and the factory resolution
//! (W1). HTTP payments are refused until BIL-18.

use rakazo_adapters::payment_wallet::{
    EmulatorWalletProvider, ProviderKind, provider_from_value, resolve_provider_kind,
};
use rakazo_core::payment_wallet::{
    ConnectResult, PurchaseCredential, PurchaseCredentialKind, PurchaseRequest, PurchaseStatus,
    WalletError, WalletProvider,
};

fn credential(provider: &EmulatorWalletProvider) -> rakazo_core::payment_wallet::WalletCredential {
    let start = futures_block(provider.begin_connect("Rakazo")).expect("begin connect");
    assert_eq!(start.user_code, "EMUL-ATOR");
    assert!(start
        .verification_url
        .starts_with("https://wallet.emulator.invalid/connect/"));
    assert_eq!(start.interval_ms, 1000);
    match futures_block(provider.poll_connect(&start.state)) {
        Ok(ConnectResult::Connected { credential }) => credential,
        other => panic!("first poll connects, got {other:?}"),
    }
}

fn futures_block<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(future)
}

#[test]
fn emulator_sign_in_refresh_and_revoke() {
    let provider = EmulatorWalletProvider::new();
    assert_eq!(provider.id(), "emulator");
    assert_eq!(provider.display_name(), "Emulator Wallet");
    assert!(provider.offline());
    assert_eq!(
        provider.credentials(),
        &[
            PurchaseCredentialKind::Card,
            PurchaseCredentialKind::PayToken,
            PurchaseCredentialKind::HttpPayment,
        ]
    );

    let credential = credential(&provider);
    assert!(credential.secret.starts_with("emulator_token_"));
    assert!(credential.refresh_at.is_some());

    // Refresh rotates: the old secret is refused.
    let next = futures_block(provider.refresh(&credential));
    let next = next.expect("refresh works");
    assert_ne!(next.secret, credential.secret);
    assert_eq!(
        futures_block(provider.refresh(&credential)),
        Err(WalletError::Disconnected)
    );

    // Disconnect revokes in this process.
    futures_block(provider.disconnect(&next)).expect("disconnect");
    assert_eq!(
        futures_block(provider.refresh(&next)),
        Err(WalletError::Disconnected)
    );

    // A foreign secret is disconnected, never accepted.
    let foreign = rakazo_core::payment_wallet::WalletCredential {
        secret: "elsewhere".to_owned(),
        refresh_at: None,
    };
    assert_eq!(
        futures_block(provider.refresh(&foreign)),
        Err(WalletError::Disconnected)
    );
}

#[test]
fn emulator_purchases() {
    let provider = EmulatorWalletProvider::new();
    let credential = credential(&provider);
    let card_request = PurchaseRequest {
        credential: PurchaseCredential::Card {
            merchant_name: "Shop".to_owned(),
            merchant_url: "https://shop.example".to_owned(),
        },
        amount: 500,
        currency: "usd".to_owned(),
        reason: "because".to_owned(),
        idempotency_key: "op-1".to_owned(),
    };
    let created = futures_block(provider.create_purchase(&credential, &card_request))
        .expect("create");
    assert_eq!(created.status, PurchaseStatus::PendingApproval);
    assert!(created
        .approval_url
        .expect("approval url")
        .starts_with("https://wallet.emulator.invalid/approve/emulator_purchase_500_"));

    // Reveal before the first read refuses.
    assert_eq!(
        futures_block(provider.reveal_card(&credential, &created.id)),
        Err(WalletError::Rejected(
            "The purchase is not approved.".to_owned()
        ))
    );

    let read = futures_block(provider.get_purchase(&credential, &created.id)).expect("read");
    assert_eq!(read.status, PurchaseStatus::Approved);
    let card = read.card.expect("card summary");
    assert_eq!((card.brand.as_str(), card.last4.as_str()), ("visa", "4242"));
    assert_eq!((card.exp_month, card.exp_year), (12, 2034));
    let address = card.billing_address.expect("address");
    assert_eq!(address.name, "Test User");
    assert_eq!(address.country, "US");
    assert!(address.postal_code.is_none());

    let secret = futures_block(provider.reveal_card(&credential, &created.id)).expect("reveal");
    assert_eq!(secret.number, "4242424242424242");
    assert_eq!(secret.cvc.as_deref(), Some("123"));

    // Pay token purchase: id carries the kind, reveal
    // needs a prior read, wrong kind refuses.
    let token_request = PurchaseRequest {
        credential: PurchaseCredential::PayToken {
            merchant_account_id: "acct_1".to_owned(),
        },
        amount: 700,
        currency: "usd".to_owned(),
        reason: "because".to_owned(),
        idempotency_key: "op-2".to_owned(),
    };
    let created = futures_block(provider.create_purchase(&credential, &token_request))
        .expect("create token purchase");
    assert!(created.id.ends_with("_pay_token"), "{}", created.id);
    assert_eq!(
        futures_block(provider.reveal_pay_token(&credential, &created.id)),
        Err(WalletError::Rejected(
            "The purchase is not approved.".to_owned()
        ))
    );
    let read = futures_block(provider.get_purchase(&credential, &created.id)).expect("read");
    assert_eq!(read.status, PurchaseStatus::Approved);
    assert!(read.card.is_none());
    let token = futures_block(provider.reveal_pay_token(&credential, &created.id)).expect("reveal");
    assert!(token.starts_with("emulator_pay_token_"), "{token}");
    assert_eq!(
        futures_block(provider.reveal_card(&credential, &created.id)),
        Err(WalletError::Rejected(
            "The purchase is not approved.".to_owned()
        ))
    );

    // Above the deny threshold reads denied and never
    // reveals.
    let big = PurchaseRequest {
        amount: 100_001,
        ..card_request.clone()
    };
    let created = futures_block(provider.create_purchase(&credential, &big)).expect("create big");
    let read = futures_block(provider.get_purchase(&credential, &created.id)).expect("read big");
    assert_eq!(read.status, PurchaseStatus::Denied);
    assert_eq!(
        futures_block(provider.reveal_card(&credential, &created.id)),
        Err(WalletError::Rejected(
            "The purchase is not approved.".to_owned()
        ))
    );

    // Unknown purchase id.
    assert_eq!(
        futures_block(provider.get_purchase(&credential, "nope")),
        Err(WalletError::Rejected("The purchase was not found.".to_owned()))
    );

    // HTTP payments (BIL-18): the private MppTest
    // format reads, creates and authorizes; a changed
    // ask refuses.
    assert_eq!(
        futures_block(provider.read_http_payment_challenge("x")),
        Ok(None)
    );
    let challenge = futures_block(
        provider.read_http_payment_challenge("MppTest amount=500 currency=USD"),
    )
    .expect("read")
    .expect("challenge");
    assert_eq!((challenge.amount, challenge.currency.as_str()), (500, "usd"));
    let http_request = PurchaseRequest {
        credential: PurchaseCredential::HttpPayment {
            challenge: challenge.challenge.clone(),
        },
        amount: 500,
        currency: "usd".to_owned(),
        reason: "because".to_owned(),
        idempotency_key: "op-3".to_owned(),
    };
    let created = futures_block(provider.create_purchase(&credential, &http_request))
        .expect("create http purchase");
    assert!(created.id.ends_with("_http_payment"), "{}", created.id);
    let read = futures_block(provider.get_purchase(&credential, &created.id)).expect("read");
    assert_eq!(read.status, PurchaseStatus::Approved);
    assert_eq!(
        futures_block(provider.authorize_http_payment(
            &credential,
            &created.id,
            &challenge.challenge,
            "MppTest amount=900 currency=usd",
        )),
        Err(WalletError::Rejected(
            "The amount must match the payment request.".to_owned()
        ))
    );
    let authorization = futures_block(provider.authorize_http_payment(
        &credential,
        &created.id,
        &challenge.challenge,
        "MppTest amount=500 currency=usd",
    ))
    .expect("authorize");
    assert_eq!(authorization.headers.len(), 1);
    assert!(!format!("{authorization:?}").contains("proof="));
}

#[test]
fn factory_resolution() {
    assert_eq!(resolve_provider_kind(Some(" EMULATOR ")), ProviderKind::Emulator);
    assert_eq!(resolve_provider_kind(Some("Link")), ProviderKind::Link);
    assert_eq!(resolve_provider_kind(Some("other")), ProviderKind::None);
    assert!(provider_from_value(Some("emulator")).is_some());
    assert!(provider_from_value(Some("link")).is_none());
    assert!(provider_from_value(None).is_none());
}
