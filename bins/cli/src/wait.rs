//! TS source: ~/projects/rakazo/apps/cli/src/wait.ts
//!
//! Follows a task until it settles, reconnecting when a stream ends
//! early. Reconnect semantics follow core's `followStream`
//! (~/projects/rakazo/packages/core/src/primitives/follow-stream.ts;
//! Rust twin `crates/core/src/primitives/follow_stream.rs`): a
//! non-retryable refusal stops the loop, retryable failures back off,
//! and progress restarts the count. The CLI keeps `wait.ts`'s own table
//! — quick drops (a stream that opened and ended within 30 s having
//! made no news) wait 1/2/4/8/16 s and then give up — rather than
//! core's 30 s-capped open backoff, because a dropped follow is not a
//! failed open.

use std::future::Future;
use std::time::{Duration, Instant};

use crate::client::{CliError, PublicTask};

/// Waits between quick drops, long enough in all to outlast a server
/// restart (TS `RECONNECT_DELAYS_MS`).
pub(crate) const RECONNECT_DELAYS_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 16_000];

/// A stream that ends sooner than this, with no news, counts as a quick
/// drop (TS `wait.ts`).
const QUICK_WINDOW: Duration = Duration::from_secs(30);

/// Anything that can stream a task's states (the TS
/// `Pick<Client, "followTask">`); [`crate::client::Client`] implements
/// it for real, tests implement it with a script.
pub(crate) trait FollowTask {
    async fn follow_task<F: FnMut(PublicTask)>(
        &self,
        id: &str,
        on_task: &mut F,
    ) -> Result<(), CliError>;
}

fn is_retryable_api_error(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

/// The production delay between reconnects (TS default `abortableDelay`,
/// here a plain sleep: the CLI exits with the process).
pub(crate) fn sleep_delay(ms: u64) -> impl Future<Output = ()> {
    tokio::time::sleep(Duration::from_millis(ms))
}

/// Follow `task` until it settles. `delay` waits the given milliseconds
/// between reconnects (injected so tests never really wait).
pub(crate) async fn wait_for<C, F, Fut>(
    client: &C,
    task: PublicTask,
    mut delay: F,
) -> Result<PublicTask, CliError>
where
    C: FollowTask,
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = ()>,
{
    let task_id = task.id.clone();
    let mut last = task;
    // Reconnects after a dropped or closed stream; only quick drops with
    // no news count against the backoff table.
    let mut quick_drops: usize = 0;
    while last.is_working() {
        let before = last.updated_at.clone();
        let opened_at = Instant::now();
        let result = client
            .follow_task(&task_id, &mut |next: PublicTask| last = next)
            .await;
        if let Err(error) = result {
            if let CliError::Api(api) = &error
                && !is_retryable_api_error(api.status)
            {
                return Err(error);
            }
            eprintln!("Reconnecting: {error}");
        }
        let quick = opened_at.elapsed() < QUICK_WINDOW && last.updated_at == before;
        quick_drops = if quick { quick_drops + 1 } else { 0 };
        if last.is_working() && quick_drops > 0 {
            match RECONNECT_DELAYS_MS.get(quick_drops - 1) {
                Some(wait) => delay(*wait).await,
                None => {
                    return Err(CliError::message(format!(
                        "Lost the connection while task {task_id} was still working"
                    )));
                }
            }
        }
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ApiError;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    fn task(status: &str, updated_at: &str) -> PublicTask {
        PublicTask {
            id: "task_1".to_string(),
            object: "task".to_string(),
            bot_id: "bot_1".to_string(),
            status: status.to_string(),
            output: String::new(),
            question: None,
            error: None,
            created_at: "1".to_string(),
            updated_at: updated_at.to_string(),
        }
    }

    fn working() -> PublicTask {
        task("working", "1")
    }

    fn completed() -> PublicTask {
        task("completed", "2")
    }

    /// One scripted `followTask` call: fail, or stream these states and end.
    enum Step {
        Fail(CliError),
        Stream(Vec<PublicTask>),
    }

    /// A server with the given script; each `followTask` plays the next step.
    struct FakeClient {
        steps: Mutex<VecDeque<Step>>,
    }

    impl FakeClient {
        fn new(steps: Vec<Step>) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
            }
        }
    }

    impl FollowTask for FakeClient {
        async fn follow_task<F: FnMut(PublicTask)>(
            &self,
            _id: &str,
            on_task: &mut F,
        ) -> Result<(), CliError> {
            match self.steps.lock().unwrap().pop_front() {
                Some(Step::Fail(error)) => Err(error),
                Some(Step::Stream(tasks)) => {
                    for task in tasks {
                        on_task(task);
                    }
                    Ok(())
                }
                None => Ok(()),
            }
        }
    }

    fn recorder() -> (Arc<Mutex<Vec<u64>>>, impl Fn(u64) -> std::future::Ready<()>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        (calls, move |ms: u64| {
            recorded.lock().unwrap().push(ms);
            std::future::ready(())
        })
    }

    // TS wait.test.ts: waits longer after each refused connection and
    // follows the task to its end.
    #[tokio::test]
    async fn waits_longer_after_each_refused_connection() {
        let mut steps: Vec<Step> = (0..5)
            .map(|_| Step::Fail(CliError::message("fetch failed")))
            .collect();
        steps.push(Step::Stream(vec![completed()]));
        let client = FakeClient::new(steps);
        let (calls, delay) = recorder();
        let last = wait_for(&client, working(), delay).await.unwrap();
        assert_eq!(last, completed());
        assert_eq!(*calls.lock().unwrap(), [1_000, 2_000, 4_000, 8_000, 16_000]);
    }

    // TS wait.test.ts: gives up when the server stays unreachable.
    #[tokio::test]
    async fn gives_up_when_the_server_stays_unreachable() {
        let steps: Vec<Step> = (0..6)
            .map(|_| Step::Fail(CliError::message("fetch failed")))
            .collect();
        let client = FakeClient::new(steps);
        let (calls, delay) = recorder();
        let error = wait_for(&client, working(), delay).await.unwrap_err();
        assert!(
            error.to_string().contains("Lost the connection"),
            "unexpected error: {error}"
        );
        assert_eq!(*calls.lock().unwrap(), [1_000, 2_000, 4_000, 8_000, 16_000]);
    }

    // TS wait.test.ts: retries transient HTTP ApiErrors such as 502, 503,
    // and 429 before completing.
    #[tokio::test]
    async fn retries_transient_http_errors_before_completing() {
        let client = FakeClient::new(vec![
            Step::Fail(
                ApiError {
                    status: 502,
                    message: "Bad Gateway".to_string(),
                }
                .into(),
            ),
            Step::Fail(
                ApiError {
                    status: 503,
                    message: "Service Unavailable".to_string(),
                }
                .into(),
            ),
            Step::Fail(
                ApiError {
                    status: 429,
                    message: "Too Many Requests".to_string(),
                }
                .into(),
            ),
            Step::Stream(vec![completed()]),
        ]);
        let (calls, delay) = recorder();
        let last = wait_for(&client, working(), delay).await.unwrap();
        assert_eq!(last.status, "completed");
        assert_eq!(*calls.lock().unwrap(), [1_000, 2_000, 4_000]);
    }

    // TS wait.test.ts: rethrows non-retryable client ApiErrors immediately.
    #[tokio::test]
    async fn rethrows_non_retryable_client_errors_immediately() {
        let client = FakeClient::new(vec![Step::Fail(
            ApiError {
                status: 404,
                message: "Not found".to_string(),
            }
            .into(),
        )]);
        let (calls, delay) = recorder();
        let error = wait_for(&client, working(), delay).await.unwrap_err();
        assert_eq!(
            error,
            CliError::Api(ApiError {
                status: 404,
                message: "Not found".to_string()
            })
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    // A stream that made news before ending is not a quick drop: the
    // reconnect is immediate and the backoff table starts over.
    #[tokio::test]
    async fn news_resets_the_quick_drop_count() {
        let client = FakeClient::new(vec![
            Step::Fail(CliError::message("fetch failed")),
            Step::Stream(vec![task("working", "2")]),
            Step::Fail(CliError::message("fetch failed")),
            Step::Stream(vec![completed()]),
        ]);
        let (calls, delay) = recorder();
        let last = wait_for(&client, working(), delay).await.unwrap();
        assert_eq!(last.status, "completed");
        // First drop waits 1s; the news-bearing stream resets the count,
        // so the next drop waits 1s again, not 2s.
        assert_eq!(*calls.lock().unwrap(), [1_000, 1_000]);
    }
}
