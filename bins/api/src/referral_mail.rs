//! The hourly referral mail (ACC-22 R1-R7): one pass over
//! the day-old verified owners, claiming each send before
//! it goes out. TS sources:
//! `apps/api/src/email/referral-email.ts` (`sendReferralEmails`)
//! and `apps/api/src/http/hourly-sweep.ts` (`startHourlySweep`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rakazo_adapters::email::copy::EmailCopy;
use rakazo_adapters::email::{email_locale, referral};
use rakazo_db::lifecycle_mail::is_owner_role;
use rakazo_db::product_emails::{Claim, claim, referral_candidates};
use sqlx::PgPool;
use tokio::task::JoinHandle;

use crate::product_mail::unsubscribe_url;

/// The referral mail's kind in `email_sends` (R3).
pub const REFERRAL_KIND: &str = "referral-day1";
/// Candidates per pass (R3).
pub const REFERRAL_PASS_LIMIT: i64 = 100;
/// The gap between any two product mails to one person (R5).
const GAP: chrono::Duration = chrono::Duration::hours(24);

/// What one sweep needs (R1): the database, a provider, the
/// app link, the unsubscribe signer, and the copy reader.
pub struct ReferralDeps {
    pub pool: PgPool,
    pub email: rakazo_adapters::SharedMailer,
    pub app_url: String,
    pub origin: String,
    pub secret: String,
    pub copy: Arc<EmailCopy>,
}

/// The run exists only when a provider is configured,
/// billing referrals are on (BIL-9 owns that switch), and
/// the referral copy is on (R1).
pub fn enabled(provider_configured: bool, copy_available: bool, referrals_enabled: bool) -> bool {
    provider_configured && copy_available && referrals_enabled
}

/// BIL-9's referral switch (reward tier plus a provider
/// that can grant balance credit, F1). Billing is not
/// ported yet, so the run never starts; BIL-9 flips this.
fn referrals_enabled() -> bool {
    false
}

/// Whether the hourly run starts in this process (R1): a
/// configured provider, referral copy on, and BIL-9's
/// switch on.
pub fn run_enabled(provider_configured: bool, copy_available: bool) -> bool {
    enabled(provider_configured, copy_available, referrals_enabled())
}

/// The failure class of a send error, for logs that must
/// never carry the address (R6).
fn error_class(error: &rakazo_adapters::EmailError) -> &'static str {
    use rakazo_adapters::EmailError;
    match error {
        EmailError::RecipientRejected(_) => "recipient_rejected",
        EmailError::ShuttingDown(_) => "provider_shutting_down",
        EmailError::Config(_) | EmailError::BlockedInProduction(_) => "provider_configuration",
        EmailError::Transport(_) => "transport",
        EmailError::TimedOut => "provider_timeout",
        EmailError::EmulatedFailure => "emulated_failure",
    }
}

/// One pass over the candidates at `now` (R3-R6): oldest
/// first, one person after the other, never side by side.
/// The mail is built, then claimed (W5's function), then
/// sent after the claim commits; `Skip` and `NotBefore`
/// leave the person to a later pass. A failure for one
/// person is logged without the address and the next one
/// follows. `stopping` ends the pass between people.
pub async fn pass(deps: &ReferralDeps, now: chrono::NaiveDateTime, stopping: &AtomicBool) {
    let candidates = match referral_candidates(&deps.pool, now, REFERRAL_PASS_LIMIT).await {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::error!(error = %error, "referral candidate query failed");
            return;
        }
    };
    for candidate in candidates {
        if stopping.load(Ordering::SeqCst) {
            return;
        }
        // `owner` must be one whole entry of the
        // comma-separated role list (R4).
        if !candidate.roles.iter().any(|role| is_owner_role(role)) {
            continue;
        }
        if !rakazo_contracts::ids::is_valid_email(&candidate.email) {
            continue;
        }
        let locale = email_locale(candidate.locale.as_deref(), None);
        let unsubscribe = unsubscribe_url(&deps.origin, &deps.secret, &candidate.id);
        let message = match referral(
            &deps.copy,
            &candidate.name,
            &candidate.email,
            &deps.app_url,
            &unsubscribe,
            &locale,
        ) {
            Ok(message) => message,
            Err(error) => {
                tracing::error!(error = %error, "referral email build failed");
                continue;
            }
        };
        match claim(&deps.pool, &candidate.id, REFERRAL_KIND, GAP).await {
            Ok(Claim::Claimed) => {
                if let Err(error) = deps.email.send(message).await {
                    tracing::error!(
                        class = error_class(&error),
                        "referral email delivery failed"
                    );
                }
            }
            Ok(Claim::Skip | Claim::NotBefore(_)) => {}
            Err(error) => {
                tracing::error!(error = %error, "referral email claim failed");
            }
        }
    }
}

/// The running sweep, once per process (R2): its stop flag
/// and task, so shutdown can end the timer and wait for
/// the running pass.
struct Running {
    stopping: Arc<AtomicBool>,
    handle: std::sync::Mutex<Option<JoinHandle<()>>>,
}

static RUNNING: std::sync::OnceLock<Arc<Running>> = std::sync::OnceLock::new();

/// Start the hourly run when R1 holds in this process:
/// a provider is configured (or the emulator is on), the
/// referral copy is on, and BIL-9's switch is on. Called
/// once from the router build, inside the Postgres block.
pub fn start_if_enabled(pool: PgPool, secret: String) {
    let copy = rakazo_adapters::email::deployment_copy();
    if !run_enabled(
        crate::product_mail::WelcomeMail::provider_configured(),
        copy.available(rakazo_adapters::email::EmailCopyId::Referral),
    ) {
        return;
    }
    let mailer = rakazo_adapters::configured_email_provider(
        &rakazo_adapters::EmailProviderConfig::from_process_env(),
    )
    .ok()
    .flatten()
    .or_else(|| {
        rakazo_adapters::email_emulator_from_env(|key| std::env::var(key).ok())
            .ok()
            .flatten()
            .map(|emulator| Arc::new(emulator) as rakazo_adapters::SharedMailer)
    });
    let Some(email) = mailer else { return };
    let origin = crate::product_mail::origin_from_env();
    let web_origin = crate::browser_egress_routes::web_origin_from_env();
    let deps = ReferralDeps {
        pool,
        email,
        app_url: format!("{}/app", web_origin.trim_end_matches('/')),
        origin,
        secret,
        copy,
    };
    let stopping = Arc::new(AtomicBool::new(false));
    let running = Arc::new(Running {
        stopping: stopping.clone(),
        handle: std::sync::Mutex::new(Some(spawn(deps, stopping))),
    });
    let _ = RUNNING.set(running);
}

/// Stop the hourly run (R2): end the timer, then wait for
/// the running pass, which takes no further person.
pub async fn stop() {
    let Some(running) = RUNNING.get() else { return };
    running.stopping.store(true, Ordering::SeqCst);
    let handle = running.handle.lock().expect("referral run handle").take();
    if let Some(handle) = handle {
        let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    }
}

/// The hourly run (R2): once at start, then every hour; a
/// tick while the last pass still works is skipped (the
/// loop is sequential); stopping ends the timer and waits
/// for the running pass, which takes no further person.
pub fn spawn(deps: ReferralDeps, stopping: Arc<AtomicBool>) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            pass(&deps, chrono::Utc::now().naive_utc(), &stopping).await;
            let mut waited = 0u64;
            while waited < 3600 && !stopping.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_secs(1)).await;
                waited += 1;
            }
            if stopping.load(Ordering::SeqCst) {
                return;
            }
        }
    })
}
