use chrono::{DateTime, Utc};
use rakazo_db::queue::{Job, LEASE_SECS, PgJobQueue};
use sqlx::{PgPool, postgres::PgPoolOptions};

const CLAIM_RACE_TRIALS: usize = 12;

struct Fixture {
    pool: PgPool,
    queue: PgJobQueue,
    task: String,
}

impl Fixture {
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

    fn job(&self, queue: &str, key: &str) -> Job {
        Job {
            name: self.task.clone(),
            payload: serde_json::json!({}),
            queue_name: Some(format!("{}-{queue}", self.task)),
            available_at: None,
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

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn named_queue_claims_and_successors() {
    let fixture = Fixture::new().await;
    let scenario = Fixture {
        pool: fixture.pool.clone(),
        queue: PgJobQueue::new(fixture.pool.clone()),
        task: fixture.task.clone(),
    };
    let result = tokio::spawn(async move {
        two_workers_claim_different_names(&scenario).await;
        concurrent_enqueue_preserves_successor(&scenario).await;
    })
    .await;
    fixture.clean_up().await;
    result.expect("named queue scenarios");
}

async fn two_workers_claim_different_names(test: &Fixture) {
    let mut first = test.job("serial", "first");
    first.max_attempts = Some(1);
    let mut later = test.job("serial", "later");
    later.max_attempts = Some(1);
    let independent = test.job("independent", "independent");
    let tasks = [test.task.clone()];

    // Separate transactions race for two due rows of the same name.
    for _ in 0..CLAIM_RACE_TRIALS {
        for job in [&first, &later, &independent] {
            test.queue.enqueue(job).await.expect("enqueue fixture job");
        }
        let (left, right) = tokio::join!(
            test.queue.claim_supported("left", None, &tasks),
            test.queue.claim_supported("right", None, &tasks)
        );
        let left = left.expect("left claim").expect("left job");
        let right = right.expect("right claim").expect("right job");
        assert_ne!(left.queue_name, right.queue_name);
        let (serial, parallel) = if left.queue_name == independent.queue_name {
            (right, left)
        } else {
            (left, right)
        };
        assert_eq!(parallel.queue_name, independent.queue_name);
        let pending_key = if serial.replace_key == first.replace_key {
            &later.replace_key
        } else {
            assert_eq!(serial.replace_key, later.replace_key);
            &first.replace_key
        };
        assert!(
            test.queue
                .ack(&parallel)
                .await
                .expect("ack independent job")
        );
        assert!(
            test.queue
                .claim_supported("third", None, &tasks)
                .await
                .expect("check for blocked job")
                .is_none()
        );

        sqlx::query(
            "UPDATE public.rakazo_jobs SET locked_at = now() - make_interval(secs => $2)
             WHERE id = $1",
        )
        .bind(serial.id)
        .bind((LEASE_SECS + 1) as f64)
        .execute(&test.pool)
        .await
        .expect("expire the exhausted job's lease");
        let successor = test
            .queue
            .claim_supported("third", None, &tasks)
            .await
            .expect("claim after lease expiry")
            .expect("expired lease leaves its queue available");
        assert_eq!(&successor.replace_key, pending_key);
        assert!(
            !test
                .queue
                .renew(&serial)
                .await
                .expect("reject expired heartbeat")
        );
        assert!(test.queue.ack(&successor).await.expect("ack successor"));
        assert!(
            test.queue
                .ack(&serial)
                .await
                .expect("remove exhausted fixture job")
        );
    }
}

async fn concurrent_enqueue_preserves_successor(test: &Fixture) {
    let job = test.job("reschedule", "recheck");
    let tasks = [test.task.clone()];
    test.queue.enqueue(&job).await.expect("enqueue current job");
    let claimed = test
        .queue
        .claim_supported("handler", None, &tasks)
        .await
        .expect("claim current job")
        .expect("current job");

    let read_claim = || {
        sqlx::query_as::<_, (Option<String>, DateTime<Utc>, String)>(
            "SELECT key, locked_at, locked_by FROM public.rakazo_jobs WHERE id = $1",
        )
        .bind(claimed.id)
        .fetch_one(&test.pool)
    };
    let before = read_claim().await.expect("read current lease");

    let mut tx = test.pool.begin().await.expect("begin registration");
    PgJobQueue::enqueue_after_claim_in(&mut tx, &job)
        .await
        .expect("enqueue successor as part of registration");
    tx.rollback().await.expect("roll back registration");
    assert_eq!(read_claim().await.expect("lease after rollback"), before);

    let (first, second) = tokio::join!(
        async {
            let mut tx = test
                .pool
                .begin()
                .await
                .expect("begin concurrent registration");
            PgJobQueue::enqueue_after_claim_in(&mut tx, &job)
                .await
                .expect("transactional enqueue");
            tx.commit().await
        },
        test.queue.enqueue_after_claim(&job)
    );
    first.expect("commit transactional enqueue");
    second.expect("standalone enqueue");
    let after = read_claim().await.expect("read detached lease");
    assert_eq!(after, (None, before.1, before.2));

    let rows = sqlx::query_as::<_, (i64, Option<String>)>(
        "SELECT id, key FROM public.rakazo_jobs WHERE task = $1 AND id <> $2",
    )
    .bind(&test.task)
    .bind(claimed.id)
    .fetch_all(&test.pool)
    .await
    .expect("read queued successor");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, job.replace_key);
    assert!(
        test.queue
            .claim_supported("other", None, &tasks)
            .await
            .expect("check successor while handler has lease")
            .is_none()
    );

    assert!(test.queue.ack(&claimed).await.expect("handler ack"));
    let successor = test
        .queue
        .claim_supported("other", None, &tasks)
        .await
        .expect("claim surviving successor")
        .expect("surviving successor");
    assert_eq!(successor.id, rows[0].0);
    assert_eq!(successor.replace_key, job.replace_key);
    assert!(test.queue.ack(&successor).await.expect("ack successor"));
}
