use std::future::Future;

use sqlx::{PgPool, postgres::PgPoolOptions};

use super::{Job, PgJobQueue};

pub(super) struct Fixture {
    pub(super) pool: PgPool,
    pub(super) queue: PgJobQueue,
    pub(super) task: String,
}

impl Fixture {
    pub(super) async fn run<F>(scenario: impl FnOnce(Self) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let fixture = Self::new().await;
        let scenario = scenario(Self {
            pool: fixture.pool.clone(),
            queue: PgJobQueue::new(fixture.pool.clone()),
            task: fixture.task.clone(),
        });
        let result = tokio::spawn(scenario).await;
        fixture.clean_up().await;
        result.expect("named queue scenario");
    }

    async fn new() -> Self {
        let url = std::env::var("TEST_DATABASE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .unwrap_or_else(|_| panic!("connect TEST_DATABASE_URL"));
        let queue = PgJobQueue::new(pool.clone());
        queue.migrate().await.expect("install queue schema");
        let id: String = sqlx::query_scalar("SELECT gen_random_uuid()::text")
            .fetch_one(&pool)
            .await
            .expect("allocate fixture id");
        Self {
            pool,
            queue,
            task: format!("pg-named-queues-{id}"),
        }
    }

    pub(super) fn job(&self, queue: &str, key: &str) -> Job {
        Job {
            name: self.task.clone(),
            payload: serde_json::json!({}),
            queue_name: Some(format!("{}-{queue}", self.task)),
            // Due in the past: a job that becomes due "now" is not claimable yet when the
            // host steps its clock back right after the insert.
            available_at: Some(chrono::DateTime::UNIX_EPOCH),
            max_attempts: None,
            replace_key: Some(format!("{}-{key}", self.task)),
        }
    }

    async fn clean_up(self) {
        sqlx::query("DELETE FROM public.rakazo_jobs WHERE task = $1")
            .bind(&self.task)
            .execute(&self.pool)
            .await
            .expect("remove only this fixture's jobs");
        self.pool.close().await;
    }
}
