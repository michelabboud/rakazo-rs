//! MSG-12 acceptance: group membership and fan-out over PG.

use rakazo_adapters::messaging_twa::{
    Departures, MessagingInboundAttachment, MessagingInboundMessage,
};
use rakazo_api::messaging_groups::MessagingGroupsState;
use sqlx::{PgPool, Row, postgres::PgPoolOptions};

async fn connect() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    rakazo_db::PgJobQueue::new(pool.clone())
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
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

/// One person: org+space+user+bot+shared thread+identity.
struct Person {
    space: String,
    user: String,
    bot: String,
    thread: String,
    identity: String,
    address: String,
}

async fn person(pool: &PgPool, tag: &str, name: &str, mode: &str) -> Person {
    let run = uniq(tag);
    let space = format!("space_{run}");
    let user = format!("user_{run}");
    let bot = format!("bot_{run}");
    let thread = format!("thread_{run}");
    let identity = format!("identity_{run}");
    let address = format!("addr_{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Org',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .execute(pool)
    .await
    .expect("org");
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Space')
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .bind(&space)
    .execute(pool)
    .await
    .expect("space");
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1,$2,$3,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind(name)
    .bind(format!("{user}@example.invalid"))
    .execute(pool)
    .await
    .expect("user");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'Bot','blue',$4,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .bind(mode)
    .execute(pool)
    .await
    .expect("bot");
    if mode == "private" {
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "memberBotId", "memberUserId", "userId", "nextMessageSeq")
               VALUES ($1,$2,$3,$4,$4,2) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&thread)
        .bind(&space)
        .bind(&bot)
        .bind(&user)
        .execute(pool)
        .await
        .expect("member thread");
    } else {
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "nextMessageSeq")
               VALUES ($1,$2,$3,$4,2) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&thread)
        .bind(&space)
        .bind(&bot)
        .bind(&user)
        .execute(pool)
        .await
        .expect("shared thread");
    }
    sqlx::query(
        r#"INSERT INTO messaging_identities (id, provider, address, "userId", "spaceId", "botId", "createdAt", "updatedAt")
           VALUES ($1,'telegram',$2,$3,$4,$5,now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&identity)
    .bind(&address)
    .bind(&user)
    .bind(&space)
    .bind(&bot)
    .execute(pool)
    .await
    .expect("identity");
    Person {
        space,
        user,
        bot,
        thread,
        identity,
        address,
    }
}

async fn seed_member(pool: &PgPool, channel_thread: &str, p: &Person, status: &str) -> String {
    let channel_id: String = sqlx::query_scalar(
        r#"SELECT id FROM messaging_channels WHERE provider = 'telegram' AND "threadId" = $1"#,
    )
    .bind(channel_thread)
    .fetch_one(pool)
    .await
    .expect("channel must exist (send a rosterless event first)");
    sqlx::query(
        r#"INSERT INTO messaging_channel_members (id, "channelId", address, "identityId", status, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,now(),now())
           ON CONFLICT ("channelId", address) DO UPDATE SET status = EXCLUDED.status, "identityId" = EXCLUDED."identityId""#,
    )
    .bind(format!("member_{}", uniq("m")))
    .bind(&channel_id)
    .bind(&p.address)
    .bind(&p.identity)
    .bind(status)
    .execute(pool)
    .await
    .expect("seed member");
    channel_id
}

fn event(thread_id: &str, from: &str, content: &str, handle: &str) -> MessagingInboundMessage {
    MessagingInboundMessage {
        message_type: "message".to_string(),
        provider: "telegram".to_string(),
        transport: None,
        handle: handle.to_string(),
        sent_at_secs: None,
        thread_id: thread_id.to_string(),
        is_direct: false,
        from: from.to_string(),
        from_label: None,
        channel_name: Some("Weekend plans".to_string()),
        participants: Vec::new(),
        departures: None,
        content: content.to_string(),
        media_url: None,
        mentions_bot: None,
        kind: None,
        reply_thread_id: None,
        sender_is_bot: None,
        roster_at_secs: None,
        attachments: Vec::new(),
        ..Default::default()
    }
}

async fn member_status(pool: &PgPool, channel_thread: &str, address: &str) -> Option<String> {
    sqlx::query_scalar(
        r#"SELECT m.status FROM messaging_channel_members m
           JOIN messaging_channels c ON c.id = m."channelId"
           WHERE c.provider = 'telegram' AND c."threadId" = $1 AND m.address = $2"#,
    )
    .bind(channel_thread)
    .bind(address)
    .fetch_optional(pool)
    .await
    .expect("member status")
}

async fn runs_for(pool: &PgPool, bot: &str, trigger: &str) -> Vec<(String, String)> {
    sqlx::query(
        r#"SELECT t.prompt, r.trigger FROM runs r JOIN tasks t ON t.id = r."taskId"
           WHERE r."botId" = $1 AND r.trigger = $2 ORDER BY r."createdAt""#,
    )
    .bind(bot)
    .bind(trigger)
    .fetch_all(pool)
    .await
    .expect("runs")
    .iter()
    .map(|row| {
        (
            row.get::<String, _>("prompt"),
            row.get::<String, _>("trigger"),
        )
    })
    .collect()
}

async fn cleanup(pool: &PgPool, people: &[&Person], channel_thread: &str) {
    let channel_prefix = format!("{channel_thread}%");
    for p in people {
        let _ = sqlx::query(
            r#"DELETE FROM public.rakazo_jobs WHERE key IN (SELECT 'run:' || id FROM runs WHERE "spaceId" = $1)"#,
        )
        .bind(&p.space)
        .execute(pool)
        .await;
        let _ = sqlx::query(
            r#"DELETE FROM rakazo_runs WHERE run_id IN (SELECT id FROM runs WHERE "spaceId" = $1)"#,
        )
        .bind(&p.space)
        .execute(pool)
        .await;
        let _ = sqlx::query(r#"DELETE FROM events WHERE "spaceId" = $1"#)
            .bind(&p.space)
            .execute(pool)
            .await;
        let _ = sqlx::query(
            r#"DELETE FROM messages WHERE "threadId" IN (SELECT id FROM threads WHERE "spaceId" = $1)"#,
        )
        .bind(&p.space)
        .execute(pool)
        .await;
        let _ = sqlx::query(r#"DELETE FROM runs WHERE "spaceId" = $1"#)
            .bind(&p.space)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM tasks WHERE "spaceId" = $1"#)
            .bind(&p.space)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM routines WHERE "spaceId" = $1"#)
            .bind(&p.space)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM threads WHERE "spaceId" = $1"#)
            .bind(&p.space)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM bots WHERE "spaceId" = $1"#)
            .bind(&p.space)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM messaging_identities WHERE "spaceId" = $1"#)
            .bind(&p.space)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
            .bind(&p.user)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM spaces WHERE id = $1"#)
            .bind(&p.space)
            .execute(pool)
            .await;
        let _ = sqlx::query(r#"DELETE FROM organization WHERE id = $1"#)
            .bind(&p.space)
            .execute(pool)
            .await;
    }
    let identity_ids: Vec<&str> = people.iter().map(|p| p.identity.as_str()).collect();
    let _ = sqlx::query(
        r#"DELETE FROM messaging_outbound WHERE "threadId" LIKE $1 OR "identityId" = ANY($2::text[])"#,
    )
    .bind(&channel_prefix)
    .bind(&identity_ids)
    .execute(pool)
    .await;
    let _ = sqlx::query(r#"DELETE FROM messaging_channels WHERE "threadId" LIKE $1"#)
        .bind(&channel_prefix)
        .execute(pool)
        .await;
}

// Acceptance 1: a rosterless message from a linked sender
// invites them and is not served.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn rosterless_linked_sender_invited_not_served() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g1alice", "Alice", "shared").await;
    let group = format!("grp_{}", uniq("g1"));
    let msg = event(&group, &alice.address, "hello group", "h1");
    state.handle_channel_event(&msg).await.expect("handle");
    assert_eq!(
        member_status(&pool, &group, &alice.address)
            .await
            .as_deref(),
        Some("invited")
    );
    let invites: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM messaging_outbound WHERE "identityId" = $1 AND kind = 'dm'"#,
    )
    .bind(&alice.identity)
    .fetch_one(&pool)
    .await
    .expect("invites");
    assert_eq!(invites, 1, "one invite recorded");
    assert!(
        runs_for(&pool, &alice.bot, "messaging").await.is_empty(),
        "invited sender is not served"
    );
    cleanup(&pool, &[&alice], &group).await;
}

// Acceptance 2: an approved sender reaches member bots.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn approved_sender_reaches_member_bots() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g2alice", "Alice", "shared").await;
    let bob = person(&pool, "g2bob", "Bob", "shared").await;
    let group = format!("grp_{}", uniq("g2"));
    // Rosterless first event creates the channel.
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup event");
    seed_member(&pool, &group, &alice, "approved").await;
    seed_member(&pool, &group, &bob, "approved").await;
    state
        .handle_channel_event(&event(&group, &alice.address, "hi group", "h2"))
        .await
        .expect("fan-out");
    let bob_runs = runs_for(&pool, &bob.bot, "messaging").await;
    assert_eq!(
        bob_runs.len(),
        1,
        "Bob's bot got one ordinary turn: {bob_runs:?}"
    );
    assert!(
        bob_runs[0]
            .0
            .contains("[Group \"Weekend plans\", Alice]: hi group"),
        "prompt carries group and sender label: {}",
        bob_runs[0].0
    );
    let alice_runs = runs_for(&pool, &alice.bot, "messaging").await;
    assert_eq!(alice_runs.len(), 1, "sender's own bot is served too");
    // The stored block is the channel_message snapshot.
    let blocks: Vec<serde_json::Value> =
        sqlx::query_scalar("SELECT blocks FROM messages WHERE \"threadId\" = $1")
            .bind(&bob.thread)
            .fetch_all(&pool)
            .await
            .expect("bob messages");
    assert!(
        blocks
            .iter()
            .any(|value| value.to_string().contains("\"channel_message\"")),
        "channel_message block stored: {blocks:?}"
    );
    cleanup(&pool, &[&alice, &bob], &group).await;
}

// Acceptance 3: an unapproved sender reaches nobody; a
// deactivated sender does not even record membership.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unapproved_and_deactivated_senders_reach_nobody() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g3alice", "Alice", "shared").await;
    let bob = person(&pool, "g3bob", "Bob", "shared").await;
    let group = format!("grp_{}", uniq("g3"));
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup");
    seed_member(&pool, &group, &bob, "approved").await;
    // Alice stays invited (created by the setup event).
    state
        .handle_channel_event(&event(&group, &alice.address, "anyone there", "h3"))
        .await
        .expect("unapproved event");
    assert!(runs_for(&pool, &bob.bot, "messaging").await.is_empty());
    assert!(runs_for(&pool, &alice.bot, "messaging").await.is_empty());
    // Deactivated sender: membership is not even recorded.
    sqlx::query(r#"UPDATE "user" SET "deactivatedAt" = now() WHERE id = $1"#)
        .bind(&alice.user)
        .execute(&pool)
        .await
        .expect("deactivate alice");
    let group2 = format!("grp_{}", uniq("g3b"));
    state
        .handle_channel_event(&event(&group2, &alice.address, "hi", "h3b"))
        .await
        .expect("deactivated event");
    assert_eq!(
        member_status(&pool, &group2, &alice.address).await,
        None,
        "deactivated sender records no membership"
    );
    cleanup(&pool, &[&alice, &bob], &group).await;
    let _ = sqlx::query(r#"DELETE FROM messaging_channels WHERE "threadId" = $1"#)
        .bind(&group2)
        .execute(&pool)
        .await;
}

// Acceptance 4: roster sweep drops the absent; a stale roster
// (not newer than the recorded one) changes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn roster_sweep_and_stale_roster() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g4alice", "Alice", "shared").await;
    let bob = person(&pool, "g4bob", "Bob", "shared").await;
    let carol = person(&pool, "g4carol", "Carol", "shared").await;
    let group = format!("grp_{}", uniq("g4"));
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup");
    for p in [&alice, &bob, &carol] {
        seed_member(&pool, &group, p, "approved").await;
    }
    let t1 = 1_767_200_000i64;
    let mut msg = event(&group, &alice.address, "roster one", "h4a");
    msg.participants = vec![alice.address.clone(), bob.address.clone()];
    msg.roster_at_secs = Some(t1);
    state.handle_channel_event(&msg).await.expect("roster 1");
    assert_eq!(
        member_status(&pool, &group, &carol.address)
            .await
            .as_deref(),
        Some("left"),
        "absent member swept to left"
    );
    assert_eq!(
        member_status(&pool, &group, &bob.address).await.as_deref(),
        Some("approved")
    );
    // Same roster time again with a smaller roster: stale, no sweep.
    let mut stale = event(&group, &alice.address, "roster stale", "h4b");
    stale.participants = vec![alice.address.clone()];
    stale.roster_at_secs = Some(t1);
    state
        .handle_channel_event(&stale)
        .await
        .expect("stale roster");
    assert_eq!(
        member_status(&pool, &group, &bob.address).await.as_deref(),
        Some("approved"),
        "stale roster changes nothing"
    );
    // A newer roster sweeps again.
    let mut newer = event(&group, &alice.address, "roster two", "h4c");
    newer.participants = vec![alice.address.clone()];
    newer.roster_at_secs = Some(t1 + 60);
    state
        .handle_channel_event(&newer)
        .await
        .expect("newer roster");
    assert_eq!(
        member_status(&pool, &group, &bob.address).await.as_deref(),
        Some("left")
    );
    cleanup(&pool, &[&alice, &bob, &carol], &group).await;
}

// Acceptance 5: a roster timestamped in the future is rejected.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn future_roster_rejected() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g5alice", "Alice", "shared").await;
    let bob = person(&pool, "g5bob", "Bob", "shared").await;
    let group = format!("grp_{}", uniq("g5"));
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup");
    seed_member(&pool, &group, &alice, "approved").await;
    seed_member(&pool, &group, &bob, "approved").await;
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    let mut msg = event(&group, &alice.address, "from the future", "h5");
    msg.participants = vec![alice.address.clone()];
    msg.roster_at_secs = Some(now_secs + 3600);
    state
        .handle_channel_event(&msg)
        .await
        .expect("future roster");
    assert_eq!(
        member_status(&pool, &group, &bob.address).await.as_deref(),
        Some("approved"),
        "future roster records no membership change"
    );
    cleanup(&pool, &[&alice, &bob], &group).await;
}

// Acceptance 6: departures — the bot alone, then one address.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn departures_bot_left_and_addresses() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g6alice", "Alice", "shared").await;
    let bob = person(&pool, "g6bob", "Bob", "shared").await;
    let group = format!("grp_{}", uniq("g6"));
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup");
    seed_member(&pool, &group, &alice, "approved").await;
    seed_member(&pool, &group, &bob, "approved").await;
    let mut left = event(&group, &alice.address, "", "h6a");
    left.departures = Some(Departures {
        addresses: Vec::new(),
        bot_left: true,
    });
    state.handle_channel_event(&left).await.expect("bot left");
    assert_eq!(
        member_status(&pool, &group, &alice.address)
            .await
            .as_deref(),
        Some("left")
    );
    assert_eq!(
        member_status(&pool, &group, &bob.address).await.as_deref(),
        Some("left")
    );
    // Re-approve, then a single-address departure.
    seed_member(&pool, &group, &alice, "approved").await;
    seed_member(&pool, &group, &bob, "approved").await;
    let mut one = event(&group, &bob.address, "", "h6b");
    one.departures = Some(Departures {
        addresses: vec![alice.address.clone()],
        bot_left: false,
    });
    state.handle_channel_event(&one).await.expect("one left");
    assert_eq!(
        member_status(&pool, &group, &alice.address)
            .await
            .as_deref(),
        Some("left")
    );
    assert_eq!(
        member_status(&pool, &group, &bob.address).await.as_deref(),
        Some("approved")
    );
    assert!(
        runs_for(&pool, &bob.bot, "messaging").await.is_empty(),
        "departures never fan out"
    );
    cleanup(&pool, &[&alice, &bob], &group).await;
}

// Acceptance 7: a paused space and a private bot are skipped.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paused_space_and_private_bot_skipped() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g7alice", "Alice", "shared").await;
    let bob = person(&pool, "g7bob", "Bob", "private").await;
    let carol = person(&pool, "g7carol", "Carol", "shared").await;
    let group = format!("grp_{}", uniq("g7"));
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup");
    for p in [&alice, &bob, &carol] {
        seed_member(&pool, &group, p, "approved").await;
    }
    sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
        .bind(&carol.space)
        .execute(&pool)
        .await
        .expect("pause carol space");
    state
        .handle_channel_event(&event(&group, &alice.address, "hi all", "h7"))
        .await
        .expect("fan-out");
    assert!(
        runs_for(&pool, &bob.bot, "messaging").await.is_empty(),
        "private bot skipped"
    );
    assert!(
        runs_for(&pool, &carol.bot, "messaging").await.is_empty(),
        "paused space skipped"
    );
    assert_eq!(runs_for(&pool, &alice.bot, "messaging").await.len(), 1);
    cleanup(&pool, &[&alice, &bob, &carol], &group).await;
}

// Acceptance 8: one invite per identity; the intro posts once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn invite_dedupe_and_intro_once() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g8alice", "Alice", "shared").await;
    let group = format!("grp_{}", uniq("g8"));
    let stranger = format!("stranger_{}", uniq("x"));
    // Unlinked sender: intro queued, member invited without identity.
    state
        .handle_channel_event(&event(&group, &stranger, "hi from a stranger", "h8a"))
        .await
        .expect("stranger event");
    let intros: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM messaging_outbound WHERE kind = 'intro' AND "threadId" = $1"#,
    )
    .bind(&group)
    .fetch_one(&pool)
    .await
    .expect("intro count");
    assert_eq!(intros, 1, "intro recorded once");
    state
        .handle_channel_event(&event(&group, &stranger, "again", "h8b"))
        .await
        .expect("stranger again");
    let intros: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM messaging_outbound WHERE kind = 'intro' AND "threadId" = $1"#,
    )
    .bind(&group)
    .fetch_one(&pool)
    .await
    .expect("intro count again");
    assert_eq!(intros, 1, "intro still once");
    // Linked sender: exactly one invite row across repeats.
    state
        .handle_channel_event(&event(&group, &alice.address, "hello", "h8c"))
        .await
        .expect("alice event");
    state
        .handle_channel_event(&event(&group, &alice.address, "hello again", "h8d"))
        .await
        .expect("alice again");
    let invites: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM messaging_outbound WHERE "identityId" = $1 AND kind = 'dm'"#,
    )
    .bind(&alice.identity)
    .fetch_one(&pool)
    .await
    .expect("invite rows");
    assert_eq!(invites, 1, "one invite row for the identity");
    cleanup(&pool, &[&alice], &group).await;
}

async fn seed_routine(pool: &PgPool, p: &Person, id: &str, provider: &str, filters_json: &str) {
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, timezone,
             active, "messageProvider", "eventFilters", "updatedAt")
           VALUES ($1,$2,$3,$4,'Watch the group','routine work',ARRAY[]::text[],'UTC',true,$5,$6::jsonb,now())"#,
    )
    .bind(id)
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&p.user)
    .bind(provider)
    .bind(filters_json)
    .execute(pool)
    .await
    .expect("seed routine");
}

// Acceptance 9 (W10): a matched routine starts instead of the
// ordinary turn.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn routine_wake_beats_ordinary_turn() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g9alice", "Alice", "shared").await;
    let bob = person(&pool, "g9bob", "Bob", "shared").await;
    let group = format!("grp_{}", uniq("g9"));
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup");
    seed_member(&pool, &group, &alice, "approved").await;
    seed_member(&pool, &group, &bob, "approved").await;
    seed_routine(
        &pool,
        &bob,
        &format!("routine_{}", uniq("g9")),
        "telegram",
        "{}",
    )
    .await;
    state
        .handle_channel_event(&event(&group, &alice.address, "summarize this", "h9"))
        .await
        .expect("fan-out");
    let routine_runs = runs_for(&pool, &bob.bot, "webhook").await;
    assert_eq!(
        routine_runs.len(),
        1,
        "Bob's routine started: {routine_runs:?}"
    );
    assert!(
        routine_runs[0].0.contains("routine work"),
        "routine block present"
    );
    assert!(
        routine_runs[0].0.contains("[Messaging Event: telegram]"),
        "messaging label"
    );
    assert!(
        runs_for(&pool, &bob.bot, "messaging").await.is_empty(),
        "no ordinary turn once the routine starts"
    );
    assert_eq!(
        runs_for(&pool, &alice.bot, "messaging").await.len(),
        1,
        "Alice (no routine) gets the ordinary turn"
    );
    cleanup(&pool, &[&alice, &bob], &group).await;
}

// Acceptance 10 (W3): the routine's condition gates the start.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn routine_condition_gates_the_start() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g10alice", "Alice", "shared").await;
    let bob = person(&pool, "g10bob", "Bob", "shared").await;
    let group = format!("grp_{}", uniq("g10"));
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup");
    seed_member(&pool, &group, &alice, "approved").await;
    seed_member(&pool, &group, &bob, "approved").await;
    seed_routine(
        &pool,
        &bob,
        &format!("routine_{}", uniq("g10")),
        "telegram",
        r#"{"chat":{"contains":["secret"]}}"#,
    )
    .await;
    state
        .handle_channel_event(&event(&group, &alice.address, "hello there", "h10a"))
        .await
        .expect("plain event");
    assert!(
        runs_for(&pool, &bob.bot, "webhook").await.is_empty(),
        "condition did not match"
    );
    assert_eq!(
        runs_for(&pool, &bob.bot, "messaging").await.len(),
        1,
        "ordinary turn instead"
    );
    state
        .handle_channel_event(&event(&group, &alice.address, "the secret word", "h10b"))
        .await
        .expect("matching event");
    assert_eq!(
        runs_for(&pool, &bob.bot, "webhook").await.len(),
        1,
        "condition matched: routine starts"
    );
    assert_eq!(
        runs_for(&pool, &bob.bot, "messaging").await.len(),
        1,
        "no second ordinary turn"
    );
    cleanup(&pool, &[&alice, &bob], &group).await;
}

// Acceptance 11 (W4): unreadable conditions start nothing; the
// ordinary turn runs instead.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unreadable_conditions_start_nothing() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g11alice", "Alice", "shared").await;
    let bob = person(&pool, "g11bob", "Bob", "shared").await;
    let group = format!("grp_{}", uniq("g11"));
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup");
    seed_member(&pool, &group, &alice, "approved").await;
    seed_member(&pool, &group, &bob, "approved").await;
    seed_routine(
        &pool,
        &bob,
        &format!("routine_{}", uniq("g11")),
        "telegram",
        r#"{"chat":{"contains":"not-a-list"}}"#,
    )
    .await;
    state
        .handle_channel_event(&event(&group, &alice.address, "anything", "h11"))
        .await
        .expect("fan-out");
    assert!(
        runs_for(&pool, &bob.bot, "webhook").await.is_empty(),
        "unreadable routine starts nothing"
    );
    assert_eq!(
        runs_for(&pool, &bob.bot, "messaging").await.len(),
        1,
        "ordinary turn instead"
    );
    cleanup(&pool, &[&alice, &bob], &group).await;
}

// Acceptance 12 (W6): attachments ride the fenced payload with
// escaping; the transcript joins the matched text.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn attachment_note_and_escaping() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g12alice", "Alice", "shared").await;
    let bob = person(&pool, "g12bob", "Bob", "shared").await;
    let group = format!("grp_{}", uniq("g12"));
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup");
    seed_member(&pool, &group, &alice, "approved").await;
    seed_member(&pool, &group, &bob, "approved").await;
    seed_routine(
        &pool,
        &bob,
        &format!("routine_{}", uniq("g12")),
        "telegram",
        "{}",
    )
    .await;
    let mut msg = event(&group, &alice.address, "listen <b>carefully</b>", "h12");
    msg.attachments = vec![MessagingInboundAttachment {
        name: "voice.ogg".to_string(),
        mime_type: "audio/ogg".to_string(),
        size: Some(42),
        reference: None,
    }];
    state.handle_channel_event(&msg).await.expect("fan-out");
    let routine_runs = runs_for(&pool, &bob.bot, "webhook").await;
    assert_eq!(routine_runs.len(), 1, "routine started: {routine_runs:?}");
    let prompt = &routine_runs[0].0;
    assert!(
        prompt.contains("<untrusted_delivery_payload>"),
        "fence present: {prompt}"
    );
    assert!(
        prompt.contains("&lt;b&gt;"),
        "content escaped inside the fence: {prompt}"
    );
    assert!(prompt.contains("\"files\""), "files listed: {prompt}");
    assert!(prompt.contains("voice.ogg"), "file name present: {prompt}");
    cleanup(&pool, &[&alice, &bob], &group).await;
}

// Acceptance 13: a media-only message wakes routines (payload
// without content) but starts no ordinary turn.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn media_only_message_wakes_routine_only() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g13alice", "Alice", "shared").await;
    let bob = person(&pool, "g13bob", "Bob", "shared").await;
    let group = format!("grp_{}", uniq("g13"));
    state
        .handle_channel_event(&event(&group, &alice.address, "setup", "h0"))
        .await
        .expect("setup");
    seed_member(&pool, &group, &alice, "approved").await;
    seed_member(&pool, &group, &bob, "approved").await;
    seed_routine(
        &pool,
        &bob,
        &format!("routine_{}", uniq("g13")),
        "telegram",
        "{}",
    )
    .await;
    let mut msg = event(&group, &alice.address, "", "h13");
    msg.media_url = Some("https://cdn.example.invalid/photo.jpg".to_string());
    state.handle_channel_event(&msg).await.expect("fan-out");
    let routine_runs = runs_for(&pool, &bob.bot, "webhook").await;
    assert_eq!(
        routine_runs.len(),
        1,
        "routine wakes on media alone: {routine_runs:?}"
    );
    assert!(
        routine_runs[0].0.contains("photo.jpg"),
        "media url in payload"
    );
    assert!(
        !routine_runs[0].0.contains("\"unavailable\""),
        "available media has no unavailable marker"
    );
    assert!(
        runs_for(&pool, &bob.bot, "messaging").await.is_empty(),
        "no ordinary turn without text"
    );
    assert!(
        runs_for(&pool, &alice.bot, "messaging").await.is_empty(),
        "sender gets no ordinary turn either"
    );
    cleanup(&pool, &[&alice, &bob], &group).await;
}

// Acceptance 4 (G2): a departure in one topic ends membership
// in every topic of the same chat.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn departure_in_one_topic_ends_membership_in_all_topics() {
    let pool = connect().await;
    let state = MessagingGroupsState::new(pool.clone());
    let alice = person(&pool, "g2alice", "Alice", "shared").await;
    let chat = format!("-100{}", uniq("g2"));
    let topic_a = format!("telegram:{chat}:77");
    let topic_b = format!("telegram:{chat}:88");
    state
        .handle_channel_event(&event(&topic_a, &alice.address, "setup", "h0a"))
        .await
        .expect("setup a");
    state
        .handle_channel_event(&event(&topic_b, &alice.address, "setup", "h0b"))
        .await
        .expect("setup b");
    seed_member(&pool, &topic_a, &alice, "approved").await;
    seed_member(&pool, &topic_b, &alice, "approved").await;
    let mut left = event(&topic_a, &alice.address, "", "h2");
    left.departures = Some(Departures {
        addresses: vec![alice.address.clone()],
        bot_left: false,
    });
    state.handle_channel_event(&left).await.expect("departure");
    assert_eq!(
        member_status(&pool, &topic_a, &alice.address)
            .await
            .as_deref(),
        Some("left"),
        "departure topic"
    );
    assert_eq!(
        member_status(&pool, &topic_b, &alice.address)
            .await
            .as_deref(),
        Some("left"),
        "sibling topic ends membership too"
    );
    cleanup(&pool, &[&alice], &topic_a).await;
    cleanup(&pool, &[&alice], &topic_b).await;
}
