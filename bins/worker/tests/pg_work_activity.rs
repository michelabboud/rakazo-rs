//! MSG-23 acceptance (worker side): the work snapshot, step
//! lines, the follower's sync/throttle/retries/starts and
//! session endings, over a fake `ActivityPush` and a movable
//! clock.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rakazo_adapters::apns_activity::{ActivityPush, BoxFuture};
use rakazo_contracts::work_activity::{ActivityPushResult, WorkActivityPush};
use rakazo_db::PgJobQueue;
use rakazo_db::push_registrations::token_digest;
use rakazo_db::work_activity::{
    StepCache, claim_start, delete_card, load_cards, load_starts, register_card, register_start,
    release_start, session_ended, session_replaced, work_count, work_snapshot,
};
use rakazo_worker::work_activity::WorkFollower;
use serde_json::json;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const KEY: &str = "test-encryption-key-for-work-activity-01";

#[derive(Clone, Default)]
struct FakePush {
    sends: Arc<Mutex<Vec<(String, WorkActivityPush)>>>,
    starts: Arc<Mutex<Vec<(String, WorkActivityPush)>>>,
    script: Arc<Mutex<VecDeque<ActivityPushResult>>>,
}

impl FakePush {
    fn script(&self, results: &[ActivityPushResult]) {
        *self.script.lock().expect("lock") = results.iter().copied().collect();
    }

    fn next_result(&self) -> ActivityPushResult {
        self.script
            .lock()
            .expect("lock")
            .pop_front()
            .unwrap_or(ActivityPushResult::Sent)
    }

    fn sends(&self) -> Vec<(String, WorkActivityPush)> {
        self.sends.lock().expect("lock").clone()
    }

    fn starts(&self) -> Vec<(String, WorkActivityPush)> {
        self.starts.lock().expect("lock").clone()
    }
}

impl ActivityPush for FakePush {
    fn send<'a>(
        &'a self,
        token: &'a str,
        push: &'a WorkActivityPush,
    ) -> BoxFuture<'a, ActivityPushResult> {
        self.sends
            .lock()
            .expect("lock")
            .push((token.to_owned(), push.clone()));
        let result = self.next_result();
        Box::pin(async move { result })
    }

    fn start<'a>(
        &'a self,
        token: &'a str,
        push: &'a WorkActivityPush,
    ) -> BoxFuture<'a, ActivityPushResult> {
        self.starts
            .lock()
            .expect("lock")
            .push((token.to_owned(), push.clone()));
        let result = self.next_result();
        Box::pin(async move { result })
    }
}

#[derive(Clone)]
struct TestClock {
    now: Arc<Mutex<DateTime<Utc>>>,
}

impl TestClock {
    fn new(now: DateTime<Utc>) -> Self {
        Self {
            now: Arc::new(Mutex::new(now)),
        }
    }

    fn advance(&self, delta: chrono::Duration) {
        let mut now = self.now.lock().expect("lock");
        *now += delta;
    }

    fn as_fn(&self) -> Arc<dyn Fn() -> DateTime<Utc> + Send + Sync> {
        let clock = self.clone();
        Arc::new(move || *clock.now.lock().expect("lock"))
    }
}

async fn connect() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    PgJobQueue::new(pool.clone())
        .migrate()
        .await
        .expect("jobs schema");
    pool
}

fn uniq(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0)
    )
}

fn base_time() -> DateTime<Utc> {
    // A fixed instant; tests move the clock from here.
    DateTime::parse_from_rfc3339("2026-12-21T12:00:00Z")
        .expect("time")
        .with_timezone(&Utc)
}

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, timezone, "updatedAt")
           VALUES ($1,'User',$2,'UTC',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
    .execute(pool)
    .await
    .expect("user");
}

async fn seed_session(pool: &PgPool, id: &str, user: &str, expires_at: DateTime<Utc>) {
    sqlx::query(
        r#"INSERT INTO "session" (id, "userId", token, "expiresAt", "updatedAt")
           VALUES ($1,$2,$3,$4,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(user)
    .bind(format!("tok-{id}"))
    .bind(expires_at.naive_utc())
    .execute(pool)
    .await
    .expect("session");
}

async fn seed_bot(pool: &PgPool, id: &str, space: &str, user: &str, name: &str) {
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1,$1,'Org',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("org-{space}"))
    .execute(pool)
    .await
    .expect("org");
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
           VALUES ($1,$2,'Space',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(space)
    .bind(format!("org-{space}"))
    .execute(pool)
    .await
    .expect("space");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,$4,'blue','shared',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(name)
    .execute(pool)
    .await
    .expect("bot");
}

async fn seed_thread(
    pool: &PgPool,
    id: &str,
    space: &str,
    user: &str,
    bot: Option<&str>,
    group: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "groupId", "createdAt")
           VALUES ($1,$2,$3,$4,$5,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(bot)
    .bind(group)
    .execute(pool)
    .await
    .expect("thread");
}

#[allow(clippy::too_many_arguments)]
async fn seed_run(
    pool: &PgPool,
    id: &str,
    user: &str,
    space: &str,
    thread: &str,
    bot: &str,
    status: &str,
    trigger: &str,
    created_at: DateTime<Utc>,
) {
    sqlx::query(
        r#"INSERT INTO rakazo_runs
             (run_id, bot_id, thread_id, prompt, status, trigger, space_id, user_id, created_at, updated_at)
           VALUES ($1,$2,$3,'go',$4,$5,$6,$7,$8,$8) ON CONFLICT (run_id) DO NOTHING"#,
    )
    .bind(id)
    .bind(bot)
    .bind(thread)
    .bind(status)
    .bind(trigger)
    .bind(space)
    .bind(user)
    .bind(created_at)
    .execute(pool)
    .await
    .expect("run");
}

async fn seed_progress(
    pool: &PgPool,
    run: &str,
    space: &str,
    thread: &str,
    seq: i64,
    activity: bool,
    text: &str,
) {
    sqlx::query(
        r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId", "createdAt")
           VALUES ($1,$2,$3,'bot', $4, 'thread.progress', $5, $6, now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("ev-{run}-{seq}"))
    .bind(space)
    .bind(thread)
    .bind(seq as i32)
    .bind(json!({ "activity": activity, "text": text }))
    .bind(run)
    .execute(pool)
    .await
    .expect("progress event");
}

fn make_follower(
    pool: &PgPool,
    clock: &TestClock,
    fake: &FakePush,
    window_ms: u64,
) -> Arc<WorkFollower> {
    Arc::new(WorkFollower::with_parts(
        pool.clone(),
        KEY.to_owned(),
        None,
        Arc::new(fake.clone()),
        Duration::from_millis(window_ms),
        clock.as_fn(),
    ))
}

fn hex_token(tag: &str) -> String {
    // 64 hex chars derived from the tag's digest.
    let digest = token_digest(tag);
    digest.repeat(2)[..64].to_owned()
}

async fn wait_until<F: Fn() -> bool>(what: &str, check: F) {
    for _ in 0..100 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Acceptance 1 and 11 (W8, W9): three runs in two chats, one
/// waiting — the exact state JSON; background and helper runs
/// are not counted.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn snapshot_exact_json_and_exclusions() {
    let pool = connect().await;
    let run_tag = uniq("snap");
    let user = format!("user_{run_tag}");
    let space = format!("space_{run_tag}");
    let bot1 = format!("bot1_{run_tag}");
    let bot2 = format!("bot2_{run_tag}");
    let thread1 = format!("t1_{run_tag}");
    let thread2 = format!("t2_{run_tag}");
    let group = format!("g_{run_tag}");
    let base = base_time();
    seed_user(&pool, &user).await;
    seed_bot(&pool, &bot1, &space, &user, "Helper").await;
    seed_bot(&pool, &bot2, &space, &user, "Pal").await;
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, pinned, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,'Team',false,now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&group)
    .bind(&space)
    .bind(&user)
    .execute(&pool)
    .await
    .expect("group");
    seed_thread(&pool, &thread1, &space, &user, Some(&bot1), None).await;
    seed_thread(&pool, &thread2, &space, &user, None, Some(&group)).await;
    let hour = chrono::Duration::hours(1);
    // Oldest continuation of chat 1 (counts for `since`).
    seed_run(
        &pool,
        &format!("ra_{run_tag}"),
        &user,
        &space,
        &thread1,
        &bot1,
        "running",
        "user",
        base - hour * 4,
    )
    .await;
    seed_run(
        &pool,
        &format!("rb_{run_tag}"),
        &user,
        &space,
        &thread1,
        &bot1,
        "waiting_input",
        "user",
        base - hour * 2,
    )
    .await;
    seed_run(
        &pool,
        &format!("rc_{run_tag}"),
        &user,
        &space,
        &thread2,
        &bot2,
        "running",
        "user",
        base - hour,
    )
    .await;
    // Excluded: a background trigger and a helper run, both active.
    seed_run(
        &pool,
        &format!("rx_{run_tag}"),
        &user,
        &space,
        &thread1,
        &bot1,
        "running",
        "tickets",
        base,
    )
    .await;
    seed_run(
        &pool,
        &format!("ry_{run_tag}"),
        &user,
        &space,
        &thread2,
        &bot2,
        "running",
        "helper",
        base,
    )
    .await;
    seed_progress(
        &pool,
        &format!("rc_{run_tag}"),
        &space,
        &thread2,
        1,
        true,
        "writing tests",
    )
    .await;

    let mut steps = StepCache::new();
    let snapshot = work_snapshot(&pool, None, &user, &mut steps)
        .await
        .expect("snapshot");
    assert_eq!(snapshot.state.count, 2);
    assert_eq!(snapshot.state.waiting, 1);
    assert_eq!(snapshot.since, Some(base - hour * 4));
    assert_eq!(snapshot.newest, Some(base - hour));
    let expected = format!(
        r#"{{"count":2,"waiting":1,"rows":[{{"status":"waiting","title":"Helper","line":"","spaceId":"{space}","botId":"{bot1}"}},{{"status":"working","title":"Pal","line":"writing tests","spaceId":"{space}","groupId":"{group}"}}]}}"#
    );
    assert_eq!(snapshot.state.to_json_text(), expected);
    assert_eq!(work_count(&pool, &user).await.expect("count"), 2);
}

/// Acceptance 2 (W10): step lines — whitespace collapse, the
/// 120 cap, a cleared step, activity filtering, paging past
/// five full pages, and only-newer reads from the cache.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn step_lines_paging_and_cache() {
    let pool = connect().await;
    let run_tag = uniq("steps");
    let user = format!("user_{run_tag}");
    let space = format!("space_{run_tag}");
    let bot = format!("bot_{run_tag}");
    let thread = format!("t_{run_tag}");
    let run = format!("r_{run_tag}");
    let base = base_time();
    seed_user(&pool, &user).await;
    seed_bot(&pool, &bot, &space, &user, "Helper").await;
    seed_thread(&pool, &thread, &space, &user, Some(&bot), None).await;
    seed_run(
        &pool, &run, &user, &space, &thread, &bot, "running", "user", base,
    )
    .await;
    // The newest event is not a step; the step below it is long
    // and messy.
    seed_progress(
        &pool,
        &run,
        &space,
        &thread,
        1,
        true,
        &format!("  {}  ", "word  ".repeat(30)),
    )
    .await;
    seed_progress(&pool, &run, &space, &thread, 2, false, "not a step").await;

    let mut steps = StepCache::new();
    let snapshot = work_snapshot(&pool, None, &user, &mut steps)
        .await
        .expect("snapshot");
    let line = &snapshot.state.rows[0].line;
    assert!(
        line.chars().count() <= 120,
        "line capped: {}",
        line.chars().count()
    );
    assert!(
        line.starts_with("word word"),
        "whitespace collapsed: {line}"
    );
    assert!(!line.contains("  "), "no double spaces: {line}");

    // A whitespace-only step clears the line.
    seed_progress(&pool, &run, &space, &thread, 3, true, "   ").await;
    let snapshot = work_snapshot(&pool, None, &user, &mut steps)
        .await
        .expect("snapshot");
    assert_eq!(snapshot.state.rows[0].line, "", "empty step clears");

    // Only newer events are read: turn the older seq-2 event
    // into a step; the cache at seq 3 must ignore it.
    sqlx::query(r#"UPDATE events SET payload = $1 WHERE id = $2"#)
        .bind(json!({ "activity": true, "text": "late older step" }))
        .bind(format!("ev-{run}-2"))
        .execute(&pool)
        .await
        .expect("rewrite older event");
    let snapshot = work_snapshot(&pool, None, &user, &mut steps)
        .await
        .expect("snapshot");
    assert_eq!(
        snapshot.state.rows[0].line, "",
        "older events are not re-read"
    );

    // Paging: 255 newer non-steps above the step on page 6.
    // (Its own thread and bot: event seq is unique per thread,
    // and a bot has one shared thread.)
    let thread2 = format!("t2_{run_tag}");
    let bot2 = format!("bot2_{run_tag}");
    seed_bot(&pool, &bot2, &space, &user, "Second").await;
    seed_thread(&pool, &thread2, &space, &user, Some(&bot2), None).await;
    let run2 = format!("r2_{run_tag}");
    seed_run(
        &pool,
        &run2,
        &user,
        &space,
        &thread2,
        &bot2,
        "running",
        "user",
        base + chrono::Duration::minutes(1),
    )
    .await;
    seed_progress(&pool, &run2, &space, &thread2, 1, true, "deep step").await;
    for seq in 2..=256 {
        seed_progress(&pool, &run2, &space, &thread2, seq, false, "noise").await;
    }
    // The newer run (run2) becomes the first shown row.
    let snapshot = work_snapshot(&pool, None, &user, &mut steps)
        .await
        .expect("snapshot");
    assert_eq!(snapshot.state.rows[0].line, "deep step");
}

struct WorkFx {
    user: String,
    space: String,
    bot: String,
    thread: String,
    run: String,
    session: String,
    token: String,
}

/// One user with one running bot in one chat, a live session
/// and a registered card.
async fn setup_card(pool: &PgPool, tag: &str, base: DateTime<Utc>) -> WorkFx {
    let run_tag = uniq(tag);
    let fx = WorkFx {
        user: format!("user_{run_tag}"),
        space: format!("space_{run_tag}"),
        bot: format!("bot_{run_tag}"),
        thread: format!("t_{run_tag}"),
        run: format!("r_{run_tag}"),
        session: format!("sess_{run_tag}"),
        token: hex_token(&format!("card-{run_tag}")),
    };
    seed_user(pool, &fx.user).await;
    seed_bot(pool, &fx.bot, &fx.space, &fx.user, "Helper").await;
    seed_thread(pool, &fx.thread, &fx.space, &fx.user, Some(&fx.bot), None).await;
    seed_run(
        pool,
        &fx.run,
        &fx.user,
        &fx.space,
        &fx.thread,
        &fx.bot,
        "running",
        "user",
        base - chrono::Duration::hours(1),
    )
    .await;
    seed_session(
        pool,
        &fx.session,
        &fx.user,
        base + chrono::Duration::hours(24),
    )
    .await;
    let registered = register_card(pool, KEY, &fx.user, &fx.session, &fx.token, base)
        .await
        .expect("register card");
    assert!(registered.is_some(), "work exists, card registers");
    fx
}

/// Acceptance 3 (W12): ten changes inside one window become
/// two looks; the last change always goes out.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn throttle_collapses_burst_to_two_looks() {
    let pool = connect().await;
    let base = base_time();
    let fx = setup_card(&pool, "throttle", base).await;
    seed_progress(&pool, &fx.run, &fx.space, &fx.thread, 1, true, "step one").await;
    let clock = TestClock::new(base);
    let fake = FakePush::default();
    let follower = make_follower(&pool, &clock, &fake, 60);
    follower.user_changed(&fx.user);
    wait_until("first send", || !fake.sends().is_empty()).await;
    assert_eq!(fake.sends()[0].1.state.rows[0].line, "step one");

    seed_progress(&pool, &fx.run, &fx.space, &fx.thread, 2, true, "step two").await;
    for _ in 0..10 {
        follower.user_changed(&fx.user);
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let sends = fake.sends();
    assert_eq!(sends.len(), 2, "burst collapsed: {sends:?}");
    assert_eq!(
        sends[1].1.state.rows[0].line, "step two",
        "last change went out"
    );
}

/// Acceptance 4 (W14): an unchanged state sends nothing, and
/// the stored digest is the state digest.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unchanged_state_sends_nothing_and_stores_digest() {
    let pool = connect().await;
    let base = base_time();
    let fx = setup_card(&pool, "unchanged", base).await;
    let clock = TestClock::new(base);
    let fake = FakePush::default();
    let follower = make_follower(&pool, &clock, &fake, 60);
    follower.sync(&fx.user).await.expect("sync one");
    assert_eq!(fake.sends().len(), 1);
    follower.sync(&fx.user).await.expect("sync two");
    follower.sync(&fx.user).await.expect("sync three");
    assert_eq!(fake.sends().len(), 1, "unchanged state is not resent");

    let cards = load_cards(&pool, &fx.user).await.expect("cards");
    assert_eq!(cards.len(), 1);
    let mut steps = StepCache::new();
    let snapshot = work_snapshot(&pool, None, &fx.user, &mut steps)
        .await
        .expect("snapshot");
    assert_eq!(
        cards[0].last_state.as_deref(),
        Some(rakazo_db::work_activity::state_digest(&snapshot.state, KEY).as_str())
    );
    assert_eq!(cards[0].last_waiting, 0);
}

/// Acceptance 5 (W14–W16): when the work ends, the card gets
/// its end push and the row is gone.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ended_work_ends_card_and_drops_row() {
    let pool = connect().await;
    let base = base_time();
    let fx = setup_card(&pool, "ended", base).await;
    let clock = TestClock::new(base);
    let fake = FakePush::default();
    let follower = make_follower(&pool, &clock, &fake, 60);
    follower.sync(&fx.user).await.expect("sync");
    assert_eq!(fake.sends().len(), 1);
    assert!(!fake.sends()[0].1.ended);

    sqlx::query("UPDATE rakazo_runs SET status = 'completed' WHERE run_id = $1")
        .bind(&fx.run)
        .execute(&pool)
        .await
        .expect("complete run");
    follower.sync(&fx.user).await.expect("sync after end");
    let sends = fake.sends();
    assert_eq!(sends.len(), 2);
    let end = &sends[1].1;
    assert!(end.ended);
    assert!(end.urgent);
    assert_eq!(end.state.count, 0);
    assert!(end.state.rows.is_empty());
    assert!(
        load_cards(&pool, &fx.user).await.expect("cards").is_empty(),
        "row dropped after end"
    );
}

/// Acceptance 6 (W17): unavailable pushes retry up to four
/// times; an ending card whose retries run out is dropped.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unavailable_retries_then_succeeds_or_drops() {
    let pool = connect().await;
    let base = base_time();
    let fx = setup_card(&pool, "retry", base).await;
    let clock = TestClock::new(base);
    let fake = FakePush::default();
    fake.script(&[ActivityPushResult::Unavailable; 4]);
    let follower = make_follower(&pool, &clock, &fake, 60);
    for attempt in 0..4 {
        follower.sync(&fx.user).await.expect("sync");
        assert_eq!(fake.sends().len(), attempt + 1);
        let cards = load_cards(&pool, &fx.user).await.expect("cards");
        assert_eq!(cards.len(), 1, "card survives retries");
        assert_eq!(cards[0].last_state, None);
    }
    follower.sync(&fx.user).await.expect("sync succeeds");
    assert_eq!(fake.sends().len(), 5);
    let cards = load_cards(&pool, &fx.user).await.expect("cards");
    assert!(
        cards[0].last_state.is_some(),
        "digest recorded after success"
    );
    follower.sync(&fx.user).await.expect("sync quiet");
    assert_eq!(fake.sends().len(), 5, "no retry after success");

    // Ending card with a dead provider: dropped once retries end.
    let fx2 = setup_card(&pool, "retryend", base).await;
    sqlx::query("UPDATE rakazo_runs SET status = 'completed' WHERE run_id = $1")
        .bind(&fx2.run)
        .execute(&pool)
        .await
        .expect("complete");
    let fake2 = FakePush::default();
    fake2.script(&[ActivityPushResult::Unavailable; 8]);
    let follower2 = make_follower(&pool, &clock, &fake2, 60);
    for _ in 0..4 {
        follower2.sync(&fx2.user).await.expect("sync");
        assert_eq!(load_cards(&pool, &fx2.user).await.expect("cards").len(), 1);
    }
    follower2.sync(&fx2.user).await.expect("final sync");
    assert!(
        load_cards(&pool, &fx2.user)
            .await
            .expect("cards")
            .is_empty(),
        "ending card dropped when retries run out"
    );
}

/// Acceptance 7 (W15): urgent only when more bots wait than
/// the last recorded count (or when the card ends).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn urgent_only_when_waiting_grows() {
    let pool = connect().await;
    let base = base_time();
    let fx = setup_card(&pool, "urgent", base).await;
    let clock = TestClock::new(base);
    let fake = FakePush::default();
    let follower = make_follower(&pool, &clock, &fake, 60);
    follower.sync(&fx.user).await.expect("sync working");
    // The run starts waiting on the user.
    sqlx::query("UPDATE rakazo_runs SET status = 'waiting_input' WHERE run_id = $1")
        .bind(&fx.run)
        .execute(&pool)
        .await
        .expect("waiting");
    follower.sync(&fx.user).await.expect("sync waiting");
    // A second chat (its own bot: a bot has one shared thread)
    // starts waiting too.
    let thread2 = format!("t2_{}", fx.thread);
    let run2 = format!("r2_{}", fx.run);
    let bot2 = format!("bot2_{}", fx.bot);
    seed_bot(&pool, &bot2, &fx.space, &fx.user, "Second").await;
    seed_thread(&pool, &thread2, &fx.space, &fx.user, Some(&bot2), None).await;
    seed_run(
        &pool,
        &run2,
        &fx.user,
        &fx.space,
        &thread2,
        &bot2,
        "waiting_input",
        "user",
        base,
    )
    .await;
    follower.sync(&fx.user).await.expect("sync second waiting");
    // A plain step change while still two waiting: not urgent.
    seed_progress(&pool, &run2, &fx.space, &thread2, 1, true, "still going").await;
    sqlx::query("UPDATE rakazo_runs SET status = 'running' WHERE run_id = $1")
        .bind(&fx.run)
        .execute(&pool)
        .await
        .expect("first chat working again");
    follower.sync(&fx.user).await.expect("sync step");

    let urgents: Vec<bool> = fake.sends().iter().map(|(_, push)| push.urgent).collect();
    assert_eq!(
        urgents,
        vec![false, true, true, false],
        "sends: {:?}",
        fake.sends()
    );
    let cards = load_cards(&pool, &fx.user).await.expect("cards");
    assert_eq!(cards[0].last_waiting, 1, "waiting fell back to one");
}

/// One user whose phone can be started a card, with one run
/// of work begun at `run_started`.
async fn setup_start(
    pool: &PgPool,
    tag: &str,
    base: DateTime<Utc>,
    run_started: DateTime<Utc>,
) -> (WorkFx, String) {
    let run_tag = uniq(tag);
    let fx = WorkFx {
        user: format!("user_{run_tag}"),
        space: format!("space_{run_tag}"),
        bot: format!("bot_{run_tag}"),
        thread: format!("t_{run_tag}"),
        run: format!("r_{run_tag}"),
        session: format!("sess_{run_tag}"),
        token: hex_token(&format!("start-{run_tag}")),
    };
    seed_user(pool, &fx.user).await;
    seed_bot(pool, &fx.bot, &fx.space, &fx.user, "Helper").await;
    seed_thread(pool, &fx.thread, &fx.space, &fx.user, Some(&fx.bot), None).await;
    seed_run(
        pool,
        &fx.run,
        &fx.user,
        &fx.space,
        &fx.thread,
        &fx.bot,
        "running",
        "user",
        run_started,
    )
    .await;
    seed_session(
        pool,
        &fx.session,
        &fx.user,
        base + chrono::Duration::hours(24),
    )
    .await;
    register_start(pool, KEY, &fx.user, &fx.session, &fx.token, base)
        .await
        .expect("register start");
    let phone_token = fx.token.clone();
    (fx, phone_token)
}

/// Acceptance 8 (W18): the start grace, the claim race, the
/// restored claim after a failure, a dismissed card staying
/// dismissed, and a later start for later work.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn start_grace_claim_and_restore() {
    let pool = connect().await;
    let base = base_time();
    // Work began 5s ago: inside the grace window.
    let (fx, _phone) = setup_start(&pool, "grace", base, base - chrono::Duration::seconds(5)).await;
    let clock = TestClock::new(base);
    let fake = FakePush::default();
    let follower = make_follower(&pool, &clock, &fake, 60);
    follower.sync(&fx.user).await.expect("sync in grace");
    assert_eq!(fake.starts().len(), 0, "grace holds the start back");
    clock.advance(chrono::Duration::seconds(6));
    follower.sync(&fx.user).await.expect("sync after grace");
    assert_eq!(fake.starts().len(), 1, "started once grace passed");
    assert!(fake.starts()[0].1.urgent);
    assert!(!fake.starts()[0].1.ended);
    follower.sync(&fx.user).await.expect("sync again");
    assert_eq!(fake.starts().len(), 1, "same work is not started twice");

    // A dismissed card (startedAt long before `since`) starts
    // again, and an available failure restores the claim so
    // the retry may claim it again.
    let stale = base - chrono::Duration::hours(2);
    sqlx::query(r#"UPDATE work_activity_start_tokens SET "startedAt" = $1 WHERE "userId" = $2"#)
        .bind(stale.naive_utc())
        .bind(&fx.user)
        .execute(&pool)
        .await
        .expect("rewind start");
    fake.script(&[ActivityPushResult::Unavailable]);
    follower.sync(&fx.user).await.expect("sync failing start");
    let starts = load_starts(&pool, &fx.user).await.expect("starts");
    assert_eq!(
        starts[0].started_at,
        Some(stale),
        "claim restored after failure"
    );
    follower.sync(&fx.user).await.expect("sync retry start");
    assert_eq!(fake.starts().len(), 3, "retry starts the card");
    let starts = load_starts(&pool, &fx.user).await.expect("starts");
    assert!(
        starts[0].started_at.is_some_and(|at| at >= base),
        "claim kept after success"
    );

    // Claim race: two followers, one phone, exactly one start.
    let (fx2, phone2) = setup_start(&pool, "race", base, base - chrono::Duration::minutes(5)).await;
    let fake_a = FakePush::default();
    let fake_b = FakePush::default();
    let follower_a = make_follower(&pool, &clock, &fake_a, 60);
    let follower_b = make_follower(&pool, &clock, &fake_b, 60);
    let (first, second) = tokio::join!(follower_a.sync(&fx2.user), follower_b.sync(&fx2.user),);
    first.expect("sync a");
    second.expect("sync b");
    let started = fake_a
        .starts()
        .iter()
        .chain(fake_b.starts().iter())
        .filter(|(token, _)| token == &phone2)
        .count();
    assert_eq!(started, 1, "only one follower claimed the start");

    // An invalid start forgets the phone.
    let (fx3, _phone3) =
        setup_start(&pool, "invalid", base, base - chrono::Duration::minutes(5)).await;
    let fake3 = FakePush::default();
    fake3.script(&[ActivityPushResult::Invalid]);
    let follower3 = make_follower(&pool, &clock, &fake3, 60);
    follower3.sync(&fx3.user).await.expect("sync invalid");
    assert!(
        load_starts(&pool, &fx3.user)
            .await
            .expect("starts")
            .is_empty(),
        "invalid phone forgotten"
    );
}

/// Acceptance 9 (W19): a session ended ends its cards, a
/// replaced session moves them, an expired session ends them.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn session_ended_replaced_and_expired() {
    let pool = connect().await;
    let base = base_time();
    let clock = TestClock::new(base);

    // Ended: start rows deleted, card marked ended, sync ends it.
    let fx = setup_card(&pool, "sessend", base).await;
    register_start(
        &pool,
        KEY,
        &fx.user,
        &fx.session,
        &hex_token("phone-end"),
        base,
    )
    .await
    .expect("start row");
    session_ended(&pool, &fx.user, &fx.session)
        .await
        .expect("session ended");
    assert!(
        load_starts(&pool, &fx.user)
            .await
            .expect("starts")
            .is_empty()
    );
    let cards = load_cards(&pool, &fx.user).await.expect("cards");
    assert_eq!(cards[0].session_id, format!("ended:{}", fx.session));
    let fake = FakePush::default();
    let follower = make_follower(&pool, &clock, &fake, 60);
    follower.sync(&fx.user).await.expect("sync");
    assert_eq!(fake.sends().len(), 1);
    assert!(fake.sends()[0].1.ended, "ended session's card ends");
    assert!(load_cards(&pool, &fx.user).await.expect("cards").is_empty());

    // Replaced: rows move; the card lives on with the new session.
    let fx2 = setup_card(&pool, "sessrep", base).await;
    let next = format!("next_{}", fx2.session);
    seed_session(&pool, &next, &fx2.user, base + chrono::Duration::hours(24)).await;
    register_start(
        &pool,
        KEY,
        &fx2.user,
        &fx2.session,
        &hex_token("phone-rep"),
        base,
    )
    .await
    .expect("start row");
    session_replaced(&pool, &fx2.user, &fx2.session, &next)
        .await
        .expect("session replaced");
    let cards = load_cards(&pool, &fx2.user).await.expect("cards");
    assert_eq!(cards[0].session_id, next);
    let starts = load_starts(&pool, &fx2.user).await.expect("starts");
    assert_eq!(starts[0].session_id, next);
    let fake2 = FakePush::default();
    let follower2 = make_follower(&pool, &clock, &fake2, 60);
    follower2.sync(&fx2.user).await.expect("sync");
    assert!(
        fake2.sends().iter().all(|(_, push)| !push.ended),
        "replaced card is not ended"
    );
    assert_eq!(load_cards(&pool, &fx2.user).await.expect("cards").len(), 1);

    // Expired: the session row is past its expiry at sync time.
    let fx3 = setup_card(&pool, "seszexp", base).await;
    sqlx::query(r#"UPDATE "session" SET "expiresAt" = $1 WHERE id = $2"#)
        .bind((base - chrono::Duration::hours(1)).naive_utc())
        .bind(&fx3.session)
        .execute(&pool)
        .await
        .expect("expire session");
    let fake3 = FakePush::default();
    let follower3 = make_follower(&pool, &clock, &fake3, 60);
    follower3.sync(&fx3.user).await.expect("sync");
    assert_eq!(fake3.sends().len(), 1);
    assert!(fake3.sends()[0].1.ended, "expired session's card ends");
    assert!(
        load_cards(&pool, &fx3.user)
            .await
            .expect("cards")
            .is_empty()
    );
}

/// The claim/release primitives against the millisecond
/// column (W18): a claim stores the truncated value back.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn claim_returns_stored_started_at() {
    let pool = connect().await;
    let base = base_time();
    let (fx, _phone) = setup_start(&pool, "claim", base, base - chrono::Duration::minutes(5)).await;
    let rows = load_starts(&pool, &fx.user).await.expect("starts");
    let digest = rows[0].token_digest.clone();
    // A claim time with sub-millisecond digits is stored truncated.
    let claimed_at =
        base + chrono::Duration::milliseconds(1500) + chrono::Duration::microseconds(999);
    let claimed = claim_start(&pool, &digest, &fx.user, &fx.session, None, claimed_at)
        .await
        .expect("claim")
        .expect("claimed");
    // timestamp(3) rounds to milliseconds: 1.500999s stores as 1.501s,
    // which is exactly why the claim compares the RETURNING value.
    assert_eq!(claimed, base + chrono::Duration::milliseconds(1501));
    // A second claim against the old value now fails.
    let second = claim_start(&pool, &digest, &fx.user, &fx.session, None, claimed_at)
        .await
        .expect("second claim");
    assert_eq!(second, None);
    release_start(&pool, &digest, &fx.user, &fx.session, claimed, None)
        .await
        .expect("release");
    let rows = load_starts(&pool, &fx.user).await.expect("starts");
    assert_eq!(
        rows[0].started_at, None,
        "released back to the claimed-from value"
    );
    delete_card(&pool, &digest, &fx.user)
        .await
        .expect("cleanup");
}
