//! BIL-14 acceptance, media slice (M1, M2, M4, M6 — plan cases
//! 12 and 13): `price_media` refusal texts and free paths, the
//! two-check hold rule, and the offer rule. The computer (W)
//! and speech (V) cases land with their slices of BIL-14.
//! Gated like the other db PG suites.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;

use rakazo_db::billing::{
    HeldImage, MEDIA_REFUSAL_NO_PLAN, MEDIA_REFUSAL_TRIAL, MEDIA_REFUSAL_UNAVAILABLE, MediaKind,
    MediaPrices, PriceMediaOutcome, media_offer_capabilities, media_within_allowance, price_media,
};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'paid_limits_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new().max_connections(8).connect_lazy_with(
        options.database(&dbname).options([("TimeZone", "UTC")]),
    );
    let check = tokio::spawn({
        let pool = pool.clone();
        async move {
            rakazo_db::migrate_all(&pool).await.unwrap();
            exercise(pool).await;
        }
    })
    .await;
    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    check.unwrap();
}

fn day(text: &str) -> DateTime<Utc> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
}

async fn seed_org_space(pool: &PgPool, org: &str, space: &str) {
    sqlx::query(
        "INSERT INTO organization (id, name, slug, \"createdAt\") VALUES ($1, 'Org', $1, now())",
    )
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, $2, 'Space', now(), true)"#,
    )
    .bind(space)
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
}

async fn set_model_credits(pool: &PgPool, enabled: bool) {
    sqlx::query(
        r#"INSERT INTO deployment_settings (id, "modelCreditsEnabled", "updatedAt")
           VALUES ('default', $1, now())
           ON CONFLICT (id) DO UPDATE SET "modelCreditsEnabled" = EXCLUDED."modelCreditsEnabled",
             "updatedAt" = now()"#,
    )
    .bind(enabled)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_billing_account(pool: &PgPool, org: &str, status: &str) {
    sqlx::query(
        r#"INSERT INTO billing_accounts
             ("organizationId", "customerId", status, "byokTier", "byokPriceCents",
              "byokInterval", "currentPeriodStartsAt", "currentPeriodEndsAt", "updatedAt")
           VALUES ($1, 'cus_1', $2, 'pro', 4000, 'month',
                   '2026-03-05'::timestamp, '2026-04-05'::timestamp, now())"#,
    )
    .bind(org)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

const PRICES: MediaPrices = MediaPrices {
    image_micros: 600_000,
    video_micros: 900_000,
};

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn price_media_texts_and_free_paths() {
    with_database(|pool| async move {
        let now = day("2026-03-10");
        // Price 0 is free even for a space that does not exist.
        assert_eq!(
            price_media(
                &pool,
                "space_missing",
                MediaKind::Image,
                &MediaPrices { image_micros: 0, video_micros: 0 },
                0,
                None,
                now,
            )
            .await
            .unwrap(),
            PriceMediaOutcome::Free
        );
        // Missing space with a price: the unavailable text.
        assert_eq!(
            price_media(&pool, "space_missing", MediaKind::Image, &PRICES, 0, None, now)
                .await
                .unwrap(),
            PriceMediaOutcome::Refused(MEDIA_REFUSAL_UNAVAILABLE.to_owned())
        );

        seed_org_space(&pool, "org_1", "space_1").await;
        // Billing off: nothing is metered.
        set_model_credits(&pool, false).await;
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Image, &PRICES, 0, None, now)
                .await
                .unwrap(),
            PriceMediaOutcome::Free
        );

        set_model_credits(&pool, true).await;
        // No billing account: limit 0, the no-plan text.
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Image, &PRICES, 0, None, now)
                .await
                .unwrap(),
            PriceMediaOutcome::Refused(MEDIA_REFUSAL_NO_PLAN.to_owned())
        );

        // Trial: its own text, before the limit check.
        seed_billing_account(&pool, "org_1", "trialing").await;
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Video, &PRICES, 0, None, now)
                .await
                .unwrap(),
            PriceMediaOutcome::Refused(MEDIA_REFUSAL_TRIAL.to_owned())
        );
        sqlx::query("DELETE FROM billing_accounts WHERE \"organizationId\" = 'org_1'")
            .execute(&pool)
            .await
            .unwrap();

        // Paid pro: limit 1,000,000 micros this period.
        seed_billing_account(&pool, "org_1", "active").await;
        // Exact fit passes (media compares left < price).
        let exact = MediaPrices { image_micros: 1_000_000, video_micros: 1_000_000 };
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Image, &exact, 0, None, now)
                .await
                .unwrap(),
            PriceMediaOutcome::Charge {
                organization_id: "org_1".to_owned(),
                micros: 1_000_000,
            }
        );
        // One micro over: the balance text for the kind.
        let over = MediaPrices { image_micros: 1_000_001, video_micros: 1_000_001 };
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Image, &over, 0, None, now)
                .await
                .unwrap(),
            PriceMediaOutcome::Refused(
                "Not enough media balance left this month for this image.".to_owned()
            )
        );
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Video, &over, 0, None, now)
                .await
                .unwrap(),
            PriceMediaOutcome::Refused(
                "Not enough media balance left this month for this video.".to_owned()
            )
        );
        // Edit pricing: image price × (1 + pictures sent in).
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Image, &PRICES, 2, None, now)
                .await
                .unwrap(),
            PriceMediaOutcome::Refused(
                "Not enough media balance left this month for this image.".to_owned()
            ),
            "3 × 600,000 exceeds the 1,000,000 limit"
        );
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Video, &PRICES, 4, None, now)
                .await
                .unwrap(),
            PriceMediaOutcome::Charge {
                organization_id: "org_1".to_owned(),
                micros: 900_000,
            },
            "video price is flat regardless of input images"
        );
    })
    .await;
}

async fn seed_run(pool: &PgPool, space: &str) {
    sqlx::query(
        r#"INSERT INTO "user" ("id","name","email","updatedAt") VALUES ('user_1','T','u1@example.test',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots ("id","spaceId","userId","name","color","conversationMode","updatedAt")
           VALUES ('bot_1',$1,'user_1','T','blue','shared',now())"#,
    )
    .bind(space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads ("id","spaceId","botId","userId") VALUES ('thread_1',$1,'bot_1','user_1')"#,
    )
    .bind(space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "threadId", "botId", "userId", status, prompt, "updatedAt")
           VALUES ('task_1',$1,'thread_1','bot_1','user_1','queued','p',now())"#,
    )
    .bind(space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "updatedAt")
           VALUES ('run_1',$1,'bot_1','thread_1','task_1','user_1','queued','chat',now())"#,
    )
    .bind(space)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_media_job(
    pool: &PgPool,
    space: &str,
    id: &str,
    tool: &str,
    status: &str,
    micros: i64,
    created_at: DateTime<Utc>,
) {
    sqlx::query(
        r#"INSERT INTO external_effects
             (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "createdAt", "updatedAt")
           VALUES ($1,$2,'run_1','media_generation_job',$3,$4,
                   jsonb_build_object('tool', $5, 'charge', jsonb_build_object('organizationId','org_1','micros',$6)),
                   $7, $7)"#,
    )
    .bind(id)
    .bind(space)
    .bind(format!("idem-{id}"))
    .bind(status)
    .bind(tool)
    .bind(micros)
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn m4_second_check_counts_earlier_holds_only() {
    with_database(|pool| async move {
        let now = day("2026-03-10");
        seed_org_space(&pool, "org_1", "space_1").await;
        set_model_credits(&pool, true).await;
        seed_billing_account(&pool, "org_1", "active").await;
        seed_run(&pool, "space_1").await;

        // Limit 1,000,000; one image holds 600,000. Two image
        // holds at the same instant, ordered by id.
        let held_at = now - chrono::Duration::minutes(1);
        seed_media_job(&pool, "space_1", "eff_a", "generate_image", "media_submitting", 600_000, held_at).await;
        seed_media_job(&pool, "space_1", "eff_b", "generate_image", "media_submitting", 600_000, held_at).await;
        let held_a = HeldImage { id: "eff_a".to_owned(), created_at: held_at };
        let held_b = HeldImage { id: "eff_b".to_owned(), created_at: held_at };

        // First check (no hold of its own): the two holds together
        // leave less than one price.
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Image, &PRICES, 0, None, now)
                .await
                .unwrap(),
            PriceMediaOutcome::Refused(
                "Not enough media balance left this month for this image.".to_owned()
            )
        );
        // Second check for eff_a: counts only itself (600,000);
        // left 400,000 is compared with 0, so it passes.
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Image, &PRICES, 0, Some(&held_a), now)
                .await
                .unwrap(),
            PriceMediaOutcome::Charge {
                organization_id: "org_1".to_owned(),
                micros: 600_000,
            }
        );
        // Second check for eff_b: counts eff_a plus itself
        // (1,200,000 over the limit), so it is refused.
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Image, &PRICES, 0, Some(&held_b), now)
                .await
                .unwrap(),
            PriceMediaOutcome::Refused(
                "Not enough media balance left this month for this image.".to_owned()
            )
        );

        // A polling video counts against every check, held or not.
        seed_media_job(&pool, "space_1", "eff_v", "generate_video", "media_polling", 600_000, held_at).await;
        assert_eq!(
            price_media(&pool, "space_1", MediaKind::Image, &PRICES, 0, Some(&held_a), now)
                .await
                .unwrap(),
            PriceMediaOutcome::Refused(
                "Not enough media balance left this month for this image.".to_owned()
            )
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn m6_offer_rule() {
    with_database(|pool| async move {
        let over = MediaPrices { image_micros: 1_000_001, video_micros: 500_000 };
        assert_eq!(media_within_allowance(&over, true, true), (false, true));
        assert_eq!(media_within_allowance(&over, true, false), (false, false));

        set_model_credits(&pool, false).await;
        assert_eq!(
            media_offer_capabilities(&pool, &over, true, true).await.unwrap(),
            (true, true),
            "billing off: capabilities unchanged"
        );
        set_model_credits(&pool, true).await;
        assert_eq!(
            media_offer_capabilities(&pool, &over, true, true).await.unwrap(),
            (false, true),
            "billing on: an over-limit kind is not offered"
        );
        assert_eq!(
            media_offer_capabilities(&pool, &over, false, true).await.unwrap(),
            (false, true),
            "an incapable kind stays incapable"
        );
    })
    .await;
}
