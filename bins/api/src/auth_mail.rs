use std::sync::{Arc, Mutex};

use futures_util::{StreamExt, stream};
use rakazo_adapters::{EmailError, SharedMailer, TransactionalEmail};
use tokio::{
    sync::{mpsc, oneshot},
    task::{AbortHandle, JoinHandle},
};

use super::AuthError;

const AUTH_MAIL_CAPACITY: usize = 64;
const IDENTITY_MAIL_CAPACITY: usize = 8;
const GENERAL_MAIL_SENDERS: usize = 3;
const IDENTITY_MAIL_SENDERS: usize = 2;

tokio::task_local! {
    static ROUTER_MAIL_QUEUE: AuthMailQueue;
}

#[derive(Clone)]
pub struct AuthMailQueue(Arc<Mutex<Worker>>);

struct MailChannels<T> {
    general: T,
    identity: T,
}

#[derive(Clone, Copy)]
enum MailKind {
    General,
    Identity,
}

struct Worker {
    senders: Option<MailChannels<mpsc::Sender<Job>>>,
    start: Option<(MailChannels<mpsc::Receiver<Job>>, SharedMailer)>,
    task: Option<JoinHandle<()>>,
    abort: Option<AbortHandle>,
    general_concurrency: usize,
}

struct Job {
    message: Option<TransactionalEmail>,
    delivered: Option<oneshot::Sender<bool>>,
    /// Product mail (ACC-21 W3): the failure log line replaces
    /// the authentication one.
    label: Option<&'static str>,
}

pub(crate) struct MailPermit(mpsc::OwnedPermit<Job>);

impl AuthMailQueue {
    pub fn from_process() -> Self {
        Self::new(super::default_dev_mailer())
    }

    /// The queue the router build scoped, or a process queue
    /// over the default dev mailer (product mail, ACC-21).
    pub fn current() -> Self {
        Self::for_router(super::default_dev_mailer)
    }

    /// Build a queue around a provider, with space and senders reserved for identity codes.
    pub fn new(mailer: SharedMailer) -> Self {
        Self::bounded(
            mailer,
            AUTH_MAIL_CAPACITY - IDENTITY_MAIL_CAPACITY,
            GENERAL_MAIL_SENDERS,
        )
    }

    fn bounded(mailer: SharedMailer, capacity: usize, general_concurrency: usize) -> Self {
        let (general_sender, general_receiver) = mpsc::channel(capacity);
        let (identity_sender, identity_receiver) = mpsc::channel(IDENTITY_MAIL_CAPACITY);
        Self(Arc::new(Mutex::new(Worker {
            senders: Some(MailChannels {
                general: general_sender,
                identity: identity_sender,
            }),
            start: Some((
                MailChannels {
                    general: general_receiver,
                    identity: identity_receiver,
                },
                mailer,
            )),
            task: None,
            abort: None,
            general_concurrency,
        })))
    }

    /// Share the queue between the auth router and its server's shutdown handler.
    pub fn build_router<T>(&self, build: impl FnOnce() -> T) -> T {
        ROUTER_MAIL_QUEUE.sync_scope(self.clone(), build)
    }

    pub(super) fn for_router(default_mailer: impl FnOnce() -> SharedMailer) -> Self {
        ROUTER_MAIL_QUEUE
            .try_with(Clone::clone)
            .unwrap_or_else(|_| Self::new(default_mailer()))
    }

    pub(crate) fn reserve(&self) -> Result<MailPermit, AuthError> {
        self.reserve_for(MailKind::General)
    }

    pub(super) fn reserve_identity(&self) -> Result<MailPermit, AuthError> {
        self.reserve_for(MailKind::Identity)
    }

    fn reserve_for(&self, kind: MailKind) -> Result<MailPermit, AuthError> {
        let mut worker = self.0.lock().expect("auth mail queue poisoned");
        let Some(senders) = worker.senders.as_ref() else {
            tracing::warn!(
                class = "queue_closed",
                "authentication mail delivery failed"
            );
            return Err(mail_unavailable());
        };
        let sender = match kind {
            MailKind::General => &senders.general,
            MailKind::Identity => &senders.identity,
        };
        match sender.clone().try_reserve_owned() {
            Ok(permit) => {
                if let Some((receivers, mailer)) = worker.start.take() {
                    let task =
                        tokio::spawn(send_loop(receivers, mailer, worker.general_concurrency));
                    worker.abort = Some(task.abort_handle());
                    worker.task = Some(task);
                }
                Ok(MailPermit(permit))
            }
            Err(error) => {
                let class = match error {
                    mpsc::error::TrySendError::Full(_) => "queue_full",
                    mpsc::error::TrySendError::Closed(_) => "queue_closed",
                };
                tracing::warn!(class, "authentication mail delivery failed");
                Err(mail_unavailable())
            }
        }
    }

    /// Close admissions, then finish sending every accepted message.
    pub async fn drain(&self) {
        let task = {
            let mut worker = self.0.lock().expect("auth mail queue poisoned");
            worker.senders.take();
            worker.task.take()
        };
        if let Some(task) = task
            && task.await.is_err()
        {
            tracing::error!(
                class = "worker_failed",
                "authentication mail delivery failed"
            );
        }
    }

    pub fn abort(&self) {
        let mut worker = self.0.lock().expect("auth mail queue poisoned");
        worker.senders.take();
        if let Some(abort) = worker.abort.take() {
            abort.abort();
        }
    }
    /// Queue one product mail on the general queue (ACC-21
    /// W3): a full queue drops it with the product failure log
    /// line; the caller has already claimed the send by then,
    /// exactly as TS claims before building.
    pub fn submit_product(&self, message: TransactionalEmail) {
        const LABEL: &str = "welcome email delivery failed";
        let submitted = {
            let mut worker = self.0.lock().expect("auth mail queue poisoned");
            let reserved = worker
                .senders
                .as_ref()
                .and_then(|senders| senders.general.clone().try_reserve_owned().ok());
            match reserved {
                Some(permit) => {
                    if let Some((receivers, mailer)) = worker.start.take() {
                        let task =
                            tokio::spawn(send_loop(receivers, mailer, worker.general_concurrency));
                        worker.abort = Some(task.abort_handle());
                        worker.task = Some(task);
                    }
                    permit.send(Job {
                        message: Some(message),
                        delivered: None,
                        label: Some(LABEL),
                    });
                    true
                }
                None => false,
            }
        };
        if !submitted {
            tracing::warn!(class = "queue_full", "{LABEL}");
        }
    }

}

impl MailPermit {
    pub(crate) fn submit(self, message: Option<TransactionalEmail>) {
        self.0.send(Job {
            message,
            delivered: None,
            label: None,
        });
    }

    pub(crate) async fn deliver(self, message: TransactionalEmail) -> Result<(), AuthError> {
        let (delivered, receipt) = oneshot::channel();
        self.0.send(Job {
            message: Some(message),
            delivered: Some(delivered),
            label: None,
        });
        if receipt.await == Ok(true) {
            Ok(())
        } else {
            Err(mail_unavailable())
        }
    }
}

async fn send_loop(
    receivers: MailChannels<mpsc::Receiver<Job>>,
    mailer: SharedMailer,
    general_concurrency: usize,
) {
    tokio::join!(
        send_jobs(receivers.general, &mailer, general_concurrency),
        send_jobs(receivers.identity, &mailer, IDENTITY_MAIL_SENDERS),
    );
    if let Err(error) = mailer.drain().await {
        log_mail_failure(&error);
    }
}

async fn send_jobs(mut receiver: mpsc::Receiver<Job>, mailer: &SharedMailer, concurrency: usize) {
    // The worker task owns the deliveries so shutdown can cancel all of them together.
    stream::poll_fn(|context| receiver.poll_recv(context))
        .for_each_concurrent(concurrency, |job| async move {
            if let Some(message) = job.message {
                let result = mailer.send(message).await;
                if let Err(error) = &result {
                    log_mail_failure_labeled(error, job.label);
                }
                if let Some(delivered) = job.delivered {
                    let _ = delivered.send(result.is_ok());
                }
            }
        })
        .await;
}

pub(super) fn log_mail_failure(error: &EmailError) {
    log_mail_failure_labeled(error, None);
}

fn log_mail_failure_labeled(error: &EmailError, label: Option<&'static str>) {
    let class = match error {
        EmailError::RecipientRejected(_) => "recipient_rejected",
        EmailError::ShuttingDown(_) => "provider_shutting_down",
        EmailError::Config(_) | EmailError::BlockedInProduction(_) => "provider_configuration",
        EmailError::Transport(_) => "transport",
        EmailError::TimedOut => "provider_timeout",
        EmailError::EmulatedFailure => "emulated_failure",
    };
    let message = label.unwrap_or("authentication mail delivery failed");
    if error.is_recipient_rejected() {
        tracing::warn!(class, "{message}");
    } else {
        tracing::error!(class, "{message}");
    }
}

fn mail_unavailable() -> AuthError {
    AuthError::internal("Authentication mail delivery failed")
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::Pin,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };

    use axum::{Router, http::StatusCode};
    use rakazo_adapters::{EmailProvider, EmailProviderDescriptor, EmulatorEmail};
    use serde_json::json;
    use tokio::sync::{Notify, Semaphore};

    use super::*;
    use crate::auth_routes::{
        AuthStore, auth_router, now_unix,
        tests::{body_json, post_json},
    };

    const EMAIL: &str = "member@example.test";
    const OTHER_EMAIL: &str = "new@example.test";
    const PASSWORD: &str = "test password 1";
    const TEST_DEADLINE: Duration = Duration::from_secs(5);

    struct ControlledMailer {
        started: Notify,
        send: Semaphore,
        sent: AtomicUsize,
        drained: AtomicBool,
    }

    impl EmailProvider for ControlledMailer {
        fn describe(&self) -> EmailProviderDescriptor {
            EmulatorEmail::new().describe()
        }

        fn send<'a>(
            &'a self,
            _message: TransactionalEmail,
        ) -> Pin<Box<dyn Future<Output = Result<(), EmailError>> + Send + 'a>> {
            Box::pin(async {
                self.started.notify_one();
                self.send
                    .acquire()
                    .await
                    .expect("test mail gate open")
                    .forget();
                self.sent.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })
        }

        fn drain(&self) -> Pin<Box<dyn Future<Output = Result<(), EmailError>> + Send + '_>> {
            Box::pin(async {
                self.drained.store(true, Ordering::Relaxed);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn full_queue_returns_generic_responses_and_drains_accepted_mail() {
        let mailer = Arc::new(ControlledMailer {
            started: Notify::new(),
            send: Semaphore::new(0),
            sent: AtomicUsize::new(0),
            drained: AtomicBool::new(false),
        });
        let queue = AuthMailQueue::bounded(mailer.clone(), 1, 1);
        let store = AuthStore::new_in_memory();
        store
            .sign_up(EMAIL, PASSWORD, None, now_unix())
            .await
            .unwrap();
        let store = store
            .with_signup_policy(true, vec!["@example.test".into()])
            .with_email_enabled(true);
        let router =
            queue.build_router(|| Router::new().nest("/api/auth", auth_router(store.clone())));

        let reset_path = "/api/auth/request-password-reset";
        let otp_path = "/api/auth/email-otp/send-verification-otp";
        let first = tokio::time::timeout(
            TEST_DEADLINE,
            post_json(&router, reset_path, json!({"email": EMAIL})),
        )
        .await
        .expect("reset accepted while delivery was pending");
        let reset_body = body_json(first).await;
        tokio::time::timeout(TEST_DEADLINE, mailer.started.notified())
            .await
            .expect("first delivery started");

        let queued = post_json(
            &router,
            otp_path,
            json!({"email": EMAIL, "type": "sign-in"}),
        )
        .await;
        assert_eq!(queued.status(), StatusCode::OK);
        let queued_body = body_json(queued).await;

        for email in [EMAIL, OTHER_EMAIL] {
            let reset = post_json(&router, reset_path, json!({"email": email})).await;
            assert_eq!(reset.status(), StatusCode::OK);
            assert_eq!(body_json(reset).await, reset_body);
            let otp = post_json(
                &router,
                otp_path,
                json!({"email": email, "type": "sign-in"}),
            )
            .await;
            assert_eq!(otp.status(), StatusCode::OK);
            assert_eq!(body_json(otp).await, queued_body);
            let signup = post_json(
                &router,
                "/api/auth/sign-up/email",
                json!({"email": email, "password": PASSWORD}),
            )
            .await;
            assert_eq!(signup.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body_json(signup).await["code"], "INTERNAL_SERVER_ERROR");
        }
        assert!(
            store
                .users_by_email_matches(OTHER_EMAIL)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!store.lock().otps.contains_key(OTHER_EMAIL));

        let mut drain = Box::pin(queue.drain());
        assert!(futures_util::poll!(&mut drain).is_pending());
        assert!(queue.reserve().is_err());
        mailer.send.add_permits(2);
        tokio::time::timeout(TEST_DEADLINE, drain)
            .await
            .expect("queue drained");
        assert_eq!(mailer.sent.load(Ordering::Relaxed), 2);
        assert!(mailer.drained.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn general_delivery_runs_in_parallel() {
        let mailer = Arc::new(ControlledMailer {
            started: Notify::new(),
            send: Semaphore::new(0),
            sent: AtomicUsize::new(0),
            drained: AtomicBool::new(false),
        });
        let queue = AuthMailQueue::new(mailer.clone());
        for _ in 0..2 {
            queue
                .reserve()
                .unwrap()
                .submit(Some(TransactionalEmail::new(EMAIL, "Example", "Example")));
            tokio::time::timeout(TEST_DEADLINE, mailer.started.notified())
                .await
                .expect("delivery can start while the other is pending");
        }
        assert_eq!(mailer.sent.load(Ordering::Relaxed), 0);
        mailer.send.add_permits(2);
        tokio::time::timeout(TEST_DEADLINE, queue.drain())
            .await
            .unwrap();
        assert_eq!(mailer.sent.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn identity_code_has_capacity_when_general_mail_is_full() {
        let mailer = Arc::new(ControlledMailer {
            started: Notify::new(),
            send: Semaphore::new(0),
            sent: AtomicUsize::new(0),
            drained: AtomicBool::new(false),
        });
        let queue = AuthMailQueue::bounded(mailer.clone(), 1, 1);
        queue
            .reserve()
            .unwrap()
            .submit(Some(TransactionalEmail::new(EMAIL, "Example", "Example")));
        tokio::time::timeout(TEST_DEADLINE, mailer.started.notified())
            .await
            .unwrap();
        let held = queue.reserve().unwrap();
        assert!(queue.reserve().is_err());

        let store = AuthStore::new_in_memory().with_email_enabled(true);
        let code = store.issue_otp(EMAIL, now_unix()).await.unwrap();
        let (_, token, _) = store
            .verify_otp(EMAIL, &code, None, now_unix())
            .await
            .unwrap();
        let router = queue.build_router(|| Router::new().nest("/api/auth", auth_router(store)));
        let cookie = format!("better-auth.session_token={token}");
        let identity_request = super::super::tests::post_json_cookie(
            &router,
            "/api/auth/request-identity-code",
            json!({}),
            &cookie,
        );
        tokio::pin!(identity_request);
        tokio::select! {
            result = tokio::time::timeout(TEST_DEADLINE, mailer.started.notified()) => {
                result.expect("the identity delivery has its own sender");
            }
            response = &mut identity_request => {
                panic!("identity response before delivery: {}", response.status());
            }
        }
        // Both active sends can now finish, and the unused reservation can be returned.
        drop(held);
        mailer.send.add_permits(2);
        let response = tokio::time::timeout(TEST_DEADLINE, identity_request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::timeout(TEST_DEADLINE, queue.drain())
            .await
            .unwrap();
        assert_eq!(mailer.sent.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn signup_verification_does_not_wait_for_delivery() {
        let mailer = Arc::new(ControlledMailer {
            started: Notify::new(),
            send: Semaphore::new(0),
            sent: AtomicUsize::new(0),
            drained: AtomicBool::new(false),
        });
        let queue = AuthMailQueue::bounded(mailer.clone(), 1, 1);
        let store = AuthStore::new_in_memory()
            .with_signup_policy(true, vec!["@example.test".into()])
            .with_email_enabled(true);
        let router = queue.build_router(|| Router::new().nest("/api/auth", auth_router(store)));
        let signup = async {
            post_json(
                &router,
                "/api/auth/sign-up/email",
                json!({"email": EMAIL, "password": PASSWORD}),
            )
            .await
        };
        let first = tokio::time::timeout(TEST_DEADLINE, signup).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(body_json(first).await["token"], serde_json::Value::Null);
        tokio::time::timeout(TEST_DEADLINE, mailer.started.notified())
            .await
            .unwrap();

        let duplicate = tokio::time::timeout(
            TEST_DEADLINE,
            post_json(
                &router,
                "/api/auth/sign-up/email",
                json!({"email": EMAIL, "password": PASSWORD}),
            ),
        )
        .await
        .unwrap();
        assert_eq!(duplicate.status(), StatusCode::OK);
        assert_eq!(body_json(duplicate).await["token"], serde_json::Value::Null);
        mailer.send.add_permits(1);
        tokio::time::timeout(TEST_DEADLINE, queue.drain())
            .await
            .expect("queue drained");
        assert_eq!(mailer.sent.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn delivery_failure_reaches_waiting_caller_without_stopping_queue() {
        let mailer = Arc::new(EmulatorEmail::new());
        mailer.fail_next_sends(1);
        let queue = AuthMailQueue::bounded(mailer.clone(), 1, 1);
        let message = || TransactionalEmail::new(EMAIL, "Example", "Example");
        let failed = queue
            .reserve()
            .unwrap()
            .deliver(message())
            .await
            .unwrap_err();
        assert_eq!(failed.code, "INTERNAL_SERVER_ERROR");
        queue.reserve().unwrap().deliver(message()).await.unwrap();
        queue.drain().await;
        assert_eq!(mailer.sent_count(), 1);
    }
}
