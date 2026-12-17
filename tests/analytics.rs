mod common;

use crate::common::auth::with_new_random_test_user;
use crate::common::{assert_is_ok, with_test_environment};
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use hachimi_world_server::db::daily_activity::{DailyMetricDao, UserDailyActivityDao};
use hachimi_world_server::db::song::SongId;
use hachimi_world_server::mig::daily_activity_backfill::{apply_backfill, plan_backfill};
use hachimi_world_server::service::analytics::{
    self, active_hll_key, anonymous_play_hll_key, platform_hll_key, play_hll_key, shanghai_date,
    HLL_TTL_SECS,
};
use hachimi_world_server::util::client_ua::ClientPlatform;
use hachimi_world_server::web::routes::play_history::TouchReq;
use redis::AsyncCommands;
use serde_json::json;

#[tokio::test]
async fn tracks_daily_activity_plays_ttls_and_midnight_rollover() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let now = Utc::now();
        let today = shanghai_date(now);

        // 1. A normal authenticated non-play request with a HachimiWorld Android UA records daily
        // activity with did_play = false and platform/version parsed from UA.
        env.api
            .set_user_agent("HachimiWorld-android/1.9.2 (Google; Pixel 8; 14)");
        let resp = env.api.get("/auth/protected").await;
        assert_is_ok(resp).await;

        let activity = UserDailyActivityDao::get_by_date_and_user(&env.pool, today, user.uid)
            .await
            .unwrap()
            .expect("user_daily_activity row should exist after authenticated request");
        assert!(!activity.did_play);
        assert_eq!(activity.platform, "android");
        assert_eq!(activity.client_version.as_deref(), Some("1.9"));

        // Verify Redis HLL keys have positive bounded TTLs.
        let active_ttl: i64 = env.redis.ttl(active_hll_key(today)).await.unwrap();
        assert!(active_ttl > 0 && active_ttl <= HLL_TTL_SECS, "active_ttl={active_ttl}");
        let plat_ttl: i64 = env
            .redis
            .ttl(platform_hll_key(today, ClientPlatform::Android))
            .await
            .unwrap();
        assert!(plat_ttl > 0 && plat_ttl <= HLL_TTL_SECS, "plat_ttl={plat_ttl}");

        // 2. Playing a song upgrades did_play to true while preserving platform/client_version.
        let touch_resp = env
            .api
            .post(
                "/play_history/touch",
                &TouchReq {
                    song_id: SongId(999001),
                    source: None,
                    source_extra: None,
                },
            )
            .await;
        assert_is_ok(touch_resp).await;

        let activity_after_play =
            UserDailyActivityDao::get_by_date_and_user(&env.pool, today, user.uid)
                .await
                .unwrap()
                .unwrap();
        assert!(activity_after_play.did_play);
        assert_eq!(activity_after_play.platform, "android");
        assert_eq!(activity_after_play.client_version.as_deref(), Some("1.9"));

        let play_ttl: i64 = env.redis.ttl(play_hll_key(today)).await.unwrap();
        assert!(play_ttl > 0 && play_ttl <= HLL_TTL_SECS, "play_ttl={play_ttl}");

        // 3. Anonymous play records into anonymous HLL with TTL.
        env.api.clear_token();
        let anon_resp = env
            .api
            .post_raw("/play_history/touch_anonymous")
            .header("X-Real-IP", "203.0.113.10")
            .json(&TouchReq {
                song_id: SongId(999001),
                source: None,
                source_extra: None,
            })
            .send()
            .await
            .unwrap();
        assert_is_ok(anon_resp).await;

        let anon_ttl: i64 = env.redis.ttl(anonymous_play_hll_key(today)).await.unwrap();
        assert!(anon_ttl > 0 && anon_ttl <= HLL_TTL_SECS, "anon_ttl={anon_ttl}");

        // 4. Refreshing gauges on today returns the live counts; refreshing on tomorrow resets to 0
        // (fixing the midnight stale-gauge bug).
        let snap_today = analytics::refresh_realtime_gauges(&env.redis, now).await.unwrap();
        assert_eq!(snap_today.date, today);
        assert_eq!(snap_today.active_users, 1);
        assert_eq!(snap_today.play_users, 1);
        assert_eq!(snap_today.anonymous_play_users, 1);
        assert!(snap_today
            .by_platform
            .contains(&(ClientPlatform::Android, 1)));

        let snap_tomorrow = analytics::refresh_realtime_gauges(&env.redis, now + Duration::days(1))
            .await
            .unwrap();
        assert_eq!(snap_tomorrow.active_users, 0);
        assert_eq!(snap_tomorrow.play_users, 0);
        assert_eq!(snap_tomorrow.anonymous_play_users, 0);

        // 5. Rolling up today persists derived daily_metrics with platform and version breakdowns.
        let rolled = analytics::rollup_day(&env.pool, today).await.unwrap();
        assert_eq!(rolled.metric_date, today);
        assert_eq!(rolled.dau, 1);
        assert_eq!(rolled.play_dau, 1);
        assert_eq!(rolled.anonymous_play_dau, 1);
        assert_eq!(rolled.total_plays, 2);
        assert_eq!(rolled.new_users, 1);
        assert_eq!(rolled.platform_breakdown, json!({ "android": 1 }));
        assert_eq!(rolled.version_breakdown, json!({ "android/1.9": 1 }));

        let fetched = DailyMetricDao::get_by_date(&env.pool, today)
            .await
            .unwrap()
            .expect("daily_metrics row should be persisted");
        assert_eq!(fetched.dau, 1);
        assert_eq!(fetched.version_breakdown, json!({ "android/1.9": 1 }));
    })
    .await;
}

#[tokio::test]
async fn backfills_historical_song_plays_using_shanghai_days_idempotently() {
    with_test_environment(|env| async move {
        // Two timestamps on the SAME UTC date (2026-11-10) that fall on DIFFERENT Asia/Shanghai dates:
        // - 2026-11-10 15:30:00 UTC -> 2026-11-10 23:30:00 +08:00 (Nov 10)
        // - 2026-11-10 16:30:00 UTC -> 2026-11-11 00:30:00 +08:00 (Nov 11)
        let nov10_utc = Utc.with_ymd_and_hms(2026, 11, 10, 15, 30, 0).unwrap();
        let nov11_utc = Utc.with_ymd_and_hms(2026, 11, 10, 16, 30, 0).unwrap();
        let d10 = NaiveDate::from_ymd_opt(2026, 11, 10).unwrap();
        let d11 = NaiveDate::from_ymd_opt(2026, 11, 11).unwrap();

        sqlx::query!(
            r#"
            INSERT INTO song_plays (song_id, user_id, anonymous_uid, create_time)
            VALUES
                (1, 100001, NULL, $1),
                (2, 100001, NULL, $1),
                (1, 100002, NULL, $1),
                (1, NULL, 777001, $1),
                (1, 100001, NULL, $2),
                (2, NULL, 777002, $2)
            "#,
            nov10_utc,
            nov11_utc,
        )
        .execute(&env.pool)
        .await
        .unwrap();

        // Pre-seed a live activity row on Nov 10 with platform="jvm" and client_version="1.8"
        // to verify backfill merges did_play=true without clobbering live platform/version.
        UserDailyActivityDao::upsert(
            &env.pool,
            d10,
            hachimi_world_server::db::user::UserId(100001),
            false,
            "jvm",
            Some("1.8"),
            nov10_utc - Duration::minutes(5),
        )
        .await
        .unwrap();

        let plan = plan_backfill(&env.pool, Some(d10), Some(d11))
            .await
            .unwrap()
            .expect("plan should exist");
        assert_eq!(plan.total_days, 2);
        assert_eq!(plan.estimated_user_play_days, 3); // (d10, 100001), (d10, 100002), (d11, 100001)

        // Apply twice to confirm full idempotency
        let summary1 = apply_backfill(&env.pool, &plan).await.unwrap();
        assert_eq!(summary1.days_rolled_up, 2);
        let summary2 = apply_backfill(&env.pool, &plan).await.unwrap();
        assert_eq!(summary2.days_rolled_up, 2);

        let u1_d10 = UserDailyActivityDao::get_by_date_and_user(
            &env.pool,
            d10,
            hachimi_world_server::db::user::UserId(100001),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(u1_d10.did_play);
        assert_eq!(u1_d10.platform, "jvm");
        assert_eq!(u1_d10.client_version.as_deref(), Some("1.8"));

        let metrics = DailyMetricDao::list_range(&env.pool, d10, d11).await.unwrap();
        assert_eq!(metrics.len(), 2);

        let m10 = &metrics[0];
        assert_eq!(m10.metric_date, d10);
        assert_eq!(m10.dau, 2);
        assert_eq!(m10.play_dau, 2);
        assert_eq!(m10.anonymous_play_dau, 1);
        assert_eq!(m10.total_plays, 4);
        assert_eq!(m10.platform_breakdown, json!({ "jvm": 1, "other": 1 }));
        assert_eq!(m10.version_breakdown, json!({ "jvm/1.8": 1 }));

        let m11 = &metrics[1];
        assert_eq!(m11.metric_date, d11);
        assert_eq!(m11.dau, 1);
        assert_eq!(m11.play_dau, 1);
        assert_eq!(m11.anonymous_play_dau, 1);
        assert_eq!(m11.total_plays, 2);
    })
    .await;
}
