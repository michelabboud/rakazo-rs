use std::sync::{Arc, Mutex};

use rakazo_adapters::{EmailError, SharedMailer, TransactionalEmail};
use tokio::{
    sync::{mpsc, oneshot},
    task::{AbortHandle, JoinHandle},
};

use super::AuthError;

const AUTH_MAIL_CAPACITY: usize = 64;

tokio::task_local! {
    static ROUTER_MAIL_QUEUE: AuthMailQueue;
}

#[derive(Clone)]
pub struct AuthMailQueue(Arc<Mutex<Worker>>);

struct Worker {
    sender: Option<mpsc::Sender<Job>>,
    start: Option<(mpsc::Receiver<Job>, SharedMailer)>,
    task: Option<JoinHandle<()>>,
    abort: Option<AbortHandle>,
}

struct Job {
    message: Option<TransactionalEmail>,
    delivered: Option<oneshot::Sender<bool>>,
}

pub(super) struct MailPermit(mpsc::OwnedPermit<Job>);

impl AuthMailQueue {
    pub fn from_process() -> Self {
        Self::new(super::default_dev_mailer())
    }

    pub(super) fn new(mailer: SharedMailer) -> Self {
        Self::bounded(mailer, AUTH_MAIL_CAPACITY)
    }

    fn bounded(mailer: SharedMailer, capacity: usize) -> Self {
        let (sender, receiver) = mpsc::channel(capacity);
        Self(Arc::new(Mutex::new(Worker {
            sender: Some(sender),
            start: Some((receiver, mailer)),
            task: None,
            abort: None,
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

    pub(super) fn reserve(&self) -> Result<MailPermit, AuthError> {
        let mut worker = self.0.lock().expect("auth mail queue poisoned");
        let Some(sender) = worker.sender.clone() else {
            tracing::warn!(
                class = "queue_closed",
                "authentication mail delivery failed"
            );
            return Err(mail_unavailable());
        };
        match sender.try_reserve_owned() {
            Ok(permit) => {
                if let Some((receiver, mailer)) = worker.start.take() {
                    let task = tokio::spawn(send_loop(receiver, mailer));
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
            worker.sender.take();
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
        worker.sender.take();
        if let Some(abort) = worker.abort.take() {
            abort.abort();
        }
    }
}

impl MailPermit {
    pub(super) fn submit(self, message: Option<TransactionalEmail>) {
        self.0.send(Job {
            message,
            delivered: None,
        });
    }

    pub(super) async fn deliver(self, message: TransactionalEmail) -> Result<(), AuthError> {
        let (delivered, receipt) = oneshot::channel();
        self.0.send(Job {
            message: Some(message),
            delivered: Some(delivered),
        });
        if receipt.await == Ok(true) {
            Ok(())
        } else {
            Err(mail_unavailable())
        }
    }
}

async fn send_loop(mut receiver: mpsc::Receiver<Job>, mailer: SharedMailer) {
    while let Some(job) = receiver.recv().await {
        if let Some(message) = job.message {
            let result = mailer.send(message).await;
            if let Err(error) = &result {
                log_mail_failure(error);
            }
            if let Some(delivered) = job.delivered {
                let _ = delivered.send(result.is_ok());
            }
        }
    }
    if let Err(error) = mailer.drain().await {
        log_mail_failure(&error);
    }
}

pub(super) fn log_mail_failure(error: &EmailError) {
    let class = match error {
        EmailError::RecipientRejected(_) => "recipient_rejected",
        EmailError::ShuttingDown(_) => "provider_shutting_down",
        EmailError::Config(_) | EmailError::BlockedInProduction(_) => "provider_configuration",
        EmailError::Transport(_) => "transport",
        EmailError::TimedOut => "provider_timeout",
        EmailError::EmulatedFailure => "emulated_failure",
    };
    if error.is_recipient_rejected() {
        tracing::warn!(class, "authentication mail delivery failed");
    } else {
        tracing::error!(class, "authentication mail delivery failed");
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
        let queue = AuthMailQueue::bounded(mailer.clone(), 1);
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
    async fn signup_verification_does_not_wait_for_delivery() {
        let mailer = Arc::new(ControlledMailer {
            started: Notify::new(),
            send: Semaphore::new(0),
            sent: AtomicUsize::new(0),
            drained: AtomicBool::new(false),
        });
        let queue = AuthMailQueue::bounded(mailer.clone(), 1);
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
        let queue = AuthMailQueue::bounded(mailer.clone(), 1);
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
