use super::{
    BEGIN_READ_COMMITTED, CLAIM_JOB_SQL, Job, LEASE_SECS, PgJobQueue, START_JOB_LEASE_SQL,
    TRY_LOCK_QUEUE_SQL,
};

#[path = "fixture.rs"]
mod fixture;

use fixture::Fixture;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn claim_rechecks_a_candidate_selected_before_another_worker_commits() {
    Fixture::run(check_claim_recheck).await;
}

async fn check_claim_recheck(test: Fixture) {
    let first = test.job("serial", "first");
    let second = test.job("serial", "second");
    test.queue.enqueue(&first).await.expect("enqueue first job");
    test.queue
        .enqueue(&second)
        .await
        .expect("enqueue second job");

    let queue_name = first.queue_name.as_deref().unwrap();
    let tasks = [test.task.clone()];
    let skipped: &[String] = &[];
    let lease = LEASE_SECS.to_string();
    let candidate = || {
        sqlx::query_as::<_, (i64, Option<String>)>(CLAIM_JOB_SQL)
            .bind(skipped)
            .bind(queue_name)
            .bind(&lease)
            .bind(&tasks[..])
    };
    let try_lock = || sqlx::query_scalar::<_, bool>(TRY_LOCK_QUEUE_SQL).bind(queue_name);
    let start_lease = |id, worker| {
        sqlx::query(START_JOB_LEASE_SQL)
            .bind(id)
            .bind(worker)
            .bind(&lease)
    };

    let mut a = test.pool.begin_with(BEGIN_READ_COMMITTED).await.unwrap();
    let (a_id, a_queue) = candidate()
        .fetch_one(&mut *a)
        .await
        .expect("A selects a job");
    assert_eq!(a_queue.as_deref(), Some(queue_name));
    assert!(
        try_lock()
            .fetch_one(&mut *a)
            .await
            .expect("A locks the queue")
    );
    start_lease(a_id, "worker-a")
        .fetch_one(&mut *a)
        .await
        .expect("A starts its lease");

    // B skips A's locked row and reads the other candidate before A's lease is visible.
    let mut b = test.pool.begin_with(BEGIN_READ_COMMITTED).await.unwrap();
    let (b_id, b_queue) = candidate()
        .fetch_one(&mut *b)
        .await
        .expect("B selects a job");
    assert_ne!(b_id, a_id);
    assert_eq!(b_queue.as_deref(), Some(queue_name));

    // The lock is free after A commits, so only the lease recheck can stop B now.
    a.commit().await.expect("A commits its lease");
    assert!(
        try_lock()
            .fetch_one(&mut *b)
            .await
            .expect("B locks the queue")
    );
    let claimed = start_lease(b_id, "worker-b")
        .fetch_optional(&mut *b)
        .await
        .expect("B rechecks its candidate");
    assert!(
        claimed.is_none(),
        "B granted a second live lease for the queue"
    );
    b.rollback().await.expect("B releases its locks");
}
