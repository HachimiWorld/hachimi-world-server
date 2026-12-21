mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::create_approved_song;
use crate::common::{CommonParse, with_test_environment};
use chrono::{Days, Duration, TimeZone, Utc};
use hachimi_world_server::db::CrudDao;
use hachimi_world_server::db::playlist::{Playlist, PlaylistDao, PlaylistId};
use hachimi_world_server::db::song::{ISongDao, SongDao, SongLike, SongPlay};
use hachimi_world_server::mig::creator_play_stats_backfill::{apply_backfill, plan_backfill};
use hachimi_world_server::service::analytics::{
    reconcile_and_rollup_day, shanghai_date, shanghai_day_bounds,
};
use hachimi_world_server::service::creator_analytics::{
    self, AnalyticsRange, CreatorAnalyticsOverviewResp, CreatorSongAnalyticsResp,
};
use serde_json::json;

#[tokio::test]
async fn empty_creator_gets_valid_overview_without_creators_row() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        env.api.set_token(user.token.access_token.clone());

        let resp: CreatorAnalyticsOverviewResp = env
            .api
            .get("/creator/analytics/overview?range=7d")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(!resp.has_songs);
        assert_eq!(resp.total_songs, 0);
        assert_eq!(resp.public_songs, 0);
        assert_eq!(resp.range, "7d");
        assert_eq!(resp.granularity, "day");
        assert_eq!(resp.trend.len(), 7);
        assert_eq!(resp.summary.plays, 0);
        assert_eq!(resp.summary.unique_listeners, Some(0));
        assert!(resp.songs.is_empty());

        let all_resp: CreatorAnalyticsOverviewResp = env
            .api
            .get("/creator/analytics/overview?range=all")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(all_resp.summary.unique_listeners, None);
    })
    .await;
}

#[tokio::test]
async fn overview_song_drilldown_privacy_and_rollup_parity() {
    with_test_environment(|mut env| async move {
        let creator = with_new_random_test_user(&mut env).await;
        let listener_a = with_new_random_test_user(&mut env).await;
        let listener_b = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        let song_pub = create_approved_song(
            &mut env,
            &creator.token.access_token,
            &contributor.token.access_token,
            "Analytics Public Hit",
        )
        .await;
        let song_hidden = create_approved_song(
            &mut env,
            &creator.token.access_token,
            &contributor.token.access_token,
            "Analytics Hidden Track",
        )
        .await;
        // Mark second song hidden to verify owner analytics retain historical contribution.
        SongDao::set_hidden(&env.pool, song_hidden.id, true)
            .await
            .unwrap();

        // Remove any `creators` row to prove analytics never depend on `creators` table.
        sqlx::query("DELETE FROM creators WHERE user_id = $1")
            .bind(creator.uid.0)
            .execute(&env.pool)
            .await
            .unwrap();

        // Create 1 public playlist and 1 private playlist owned by listener_a.
        let now = Utc::now();
        let pub_pl_id: PlaylistId = PlaylistDao::insert(
            &env.pool,
            &Playlist {
                id: PlaylistId(0),
                name: "Public Community Mix".to_string(),
                description: None,
                user_id: listener_a.uid,
                cover_url: Some("https://cdn.example.com/pl.webp".to_string()),
                custom_cover: false,
                is_public: true,
                is_hidden: false,
                create_time: now,
                update_time: now,
            },
        )
        .await
        .unwrap();
        let priv_pl_id: PlaylistId = PlaylistDao::insert(
            &env.pool,
            &Playlist {
                id: PlaylistId(0),
                name: "Secret Private Mix".to_string(),
                description: None,
                user_id: listener_a.uid,
                cover_url: None,
                custom_cover: false,
                is_public: false,
                is_hidden: false,
                create_time: now,
                update_time: now,
            },
        )
        .await
        .unwrap();

        let today = shanghai_date(now);
        let two_days_ago = today.checked_sub_days(Days::new(2)).unwrap();
        let hist_ts = shanghai_day_bounds(two_days_ago).0 + Duration::hours(10);
        let today_ts = shanghai_day_bounds(today).0 + Duration::minutes(30);

        // Seed plays:
        // Historical (2 days ago):
        //   1. legacy NULL (signed listener_a) -> channel=app, scene=app.unknown
        //   2. app.home.recommend + manual (signed listener_a)
        //   3. app.playlist (public playlist) + auto (anonymous 1001)
        //   4. app.playlist (private playlist) + auto (anonymous 1002)
        //   5. web_preview.song_page + bilibili (anonymous 1001, repeat anon!)
        //   6. hidden song: vrchat.channel.hot (system/no actor)
        // Today (live):
        //   7. app.unknown (signed listener_b) -> merges with legacy into app.unknown
        //   8. app.home.creators + manual (signed listener_b)
        let plays = vec![
            SongPlay {
                id: 0,
                song_id: song_pub.id,
                user_id: Some(listener_a.uid),
                anonymous_uid: None,
                create_time: hist_ts,
                source_type: None,
                source_extra: None,
            },
            SongPlay {
                id: 0,
                song_id: song_pub.id,
                user_id: Some(listener_a.uid),
                anonymous_uid: None,
                create_time: hist_ts + Duration::minutes(5),
                source_type: Some("app.home.recommend".to_string()),
                source_extra: Some(json!({ "trigger": "manual" })),
            },
            SongPlay {
                id: 0,
                song_id: song_pub.id,
                user_id: None,
                anonymous_uid: Some(1001),
                create_time: hist_ts + Duration::minutes(10),
                source_type: Some("app.playlist".to_string()),
                source_extra: Some(json!({ "playlist_id": pub_pl_id.0, "trigger": "auto" })),
            },
            SongPlay {
                id: 0,
                song_id: song_pub.id,
                user_id: None,
                anonymous_uid: Some(1002),
                create_time: hist_ts + Duration::minutes(15),
                source_type: Some("app.playlist".to_string()),
                source_extra: Some(json!({ "playlist_id": priv_pl_id.0, "trigger": "auto" })),
            },
            SongPlay {
                id: 0,
                song_id: song_pub.id,
                user_id: None,
                anonymous_uid: Some(1001),
                create_time: hist_ts + Duration::minutes(20),
                source_type: Some("web_preview.song_page".to_string()),
                source_extra: Some(json!({ "referrer_kind": "bilibili" })),
            },
            SongPlay {
                id: 0,
                song_id: song_hidden.id,
                user_id: None,
                anonymous_uid: None,
                create_time: hist_ts + Duration::minutes(25),
                source_type: Some("vrchat.channel.hot".to_string()),
                source_extra: Some(json!({ "world": "hachimi_vinyl_lounge", "slot": 0 })),
            },
            SongPlay {
                id: 0,
                song_id: song_pub.id,
                user_id: Some(listener_b.uid),
                anonymous_uid: None,
                create_time: today_ts,
                source_type: Some("app.unknown".to_string()),
                source_extra: None,
            },
            SongPlay {
                id: 0,
                song_id: song_pub.id,
                user_id: Some(listener_b.uid),
                anonymous_uid: None,
                create_time: today_ts + Duration::minutes(5),
                source_type: Some("app.home.creators".to_string()),
                source_extra: Some(json!({ "profile_uid": creator.uid.0, "trigger": "manual" })),
            },
        ];
        SongDao::insert_plays(&env.pool, &plays).await.unwrap();

        // Seed likes: 1 from listener_a (counted), 1 self-like from creator (excluded).
        SongDao::insert_likes(
            &env.pool,
            &[
                SongLike {
                    song_id: song_pub.id,
                    user_id: listener_a.uid,
                    playback_position_secs: None,
                    create_time: today_ts,
                },
                SongLike {
                    song_id: song_pub.id,
                    user_id: creator.uid,
                    playback_position_secs: None,
                    create_time: today_ts,
                },
            ],
        )
        .await
        .unwrap();

        // Seed comments: 1 visible from listener_a (counted), 1 self-comment (excluded), 1 hidden (excluded).
        sqlx::query(
            r#"
            INSERT INTO comments (target_type, target_id, user_id, reply_to_uid, content, is_hidden, like_count, visible_reply_count, create_time, update_time)
            VALUES
                ('song', $1, $2, $3, 'great track', FALSE, 0, 0, $4, $4),
                ('song', $1, $3, $3, 'self note', FALSE, 0, 0, $4, $4),
                ('song', $1, $2, $3, 'hidden spam', TRUE, 0, 0, $4, $4)
            "#,
        )
        .bind(song_pub.id.0)
        .bind(listener_a.uid.0)
        .bind(creator.uid.0)
        .bind(today_ts)
        .execute(&env.pool)
        .await
        .unwrap();

        // 1) Compute live (before rollup).
        let live = creator_analytics::compute_overview(
            &env.pool,
            creator.uid,
            AnalyticsRange::SevenDays,
            now,
        )
        .await
        .unwrap();

        assert!(live.has_songs);
        assert_eq!(live.total_songs, 2);
        assert_eq!(live.public_songs, 1);
        assert_eq!(live.summary.plays, 8);
        assert_eq!(live.summary.lifetime_plays, 8);
        assert_eq!(live.summary.signed_plays, 4);
        assert_eq!(live.summary.anonymous_plays, 3);
        // Distinct signed: listener_a + listener_b = 2; distinct anon: 1001 + 1002 = 2 -> total 4.
        assert_eq!(live.summary.unique_signed_listeners, Some(2));
        assert_eq!(live.summary.unique_anonymous_listeners, Some(2));
        assert_eq!(live.summary.unique_listeners, Some(4));
        assert_eq!(live.summary.likes, 1);
        assert_eq!(live.summary.comments, 1);
        assert_eq!(live.legacy_plays, 1);

        // Channels sum to 8: app = 6 (1 legacy + 5 app.*), web_preview = 1, vrchat = 1.
        let ch_sum: i64 = live.channels.iter().map(|c| c.plays).sum();
        assert_eq!(ch_sum, 8);
        assert_eq!(live.channels[0].channel, "app");
        assert_eq!(live.channels[0].plays, 6);

        // Scenes sum to 8; app.unknown = 2 (1 legacy + 1 app.unknown) placed last.
        let sc_sum: i64 = live.scenes.iter().map(|s| s.plays).sum();
        assert_eq!(sc_sum, 8);
        assert_eq!(live.scenes.last().unwrap().source_type, "app.unknown");
        assert_eq!(live.scenes.last().unwrap().plays, 2);

        // Triggers: 2 manual, 2 auto.
        assert_eq!(live.triggers.len(), 2);
        assert_eq!(live.triggers[0].trigger, "manual");
        assert_eq!(live.triggers[0].plays, 2);
        assert_eq!(live.triggers[1].trigger, "auto");
        assert_eq!(live.triggers[1].plays, 2);

        // Web referrers: bilibili = 1.
        assert_eq!(live.web_referrers.len(), 1);
        assert_eq!(live.web_referrers[0].kind, "bilibili");
        assert_eq!(live.web_referrers[0].plays, 1);

        // Playlists: ONLY public playlist exposed; private playlist counted in private_playlist_plays.
        assert_eq!(live.top_playlists.len(), 1);
        assert_eq!(live.top_playlists[0].playlist_id, pub_pl_id);
        assert_eq!(live.top_playlists[0].name, "Public Community Mix");
        assert_eq!(live.top_playlists[0].plays, 1);
        assert_eq!(live.private_playlist_plays, 1);

        // 2) Run historical backfill and verify rolled-up hybrid path matches live bit-for-bit.
        let plan = plan_backfill(&env.pool, None, None)
            .await
            .unwrap()
            .expect("backfill plan should cover two_days_ago");
        let backfill_summary = apply_backfill(&env.pool, &plan).await.unwrap();
        assert!(backfill_summary.song_rows_written >= 2);

        let hybrid = creator_analytics::compute_overview(
            &env.pool,
            creator.uid,
            AnalyticsRange::SevenDays,
            now,
        )
        .await
        .unwrap();

        assert_eq!(hybrid.summary.plays, live.summary.plays);
        assert_eq!(hybrid.summary.lifetime_plays, live.summary.lifetime_plays);
        assert_eq!(hybrid.summary.signed_plays, live.summary.signed_plays);
        assert_eq!(hybrid.summary.anonymous_plays, live.summary.anonymous_plays);
        assert_eq!(hybrid.summary.unique_listeners, live.summary.unique_listeners);
        assert_eq!(hybrid.channels, live.channels);
        assert_eq!(hybrid.scenes, live.scenes);
        assert_eq!(hybrid.triggers, live.triggers);
        assert_eq!(hybrid.trend, live.trend);

        // 3) HTTP API endpoints: owner overview + owner song drilldown + unauthorized access blocked.
        env.api.set_token(creator.token.access_token.clone());
        let http_overview: CreatorAnalyticsOverviewResp = env
            .api
            .get("/creator/analytics/overview?range=7d")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(http_overview.summary.plays, 8);
        assert_eq!(http_overview.songs.len(), 2);
        assert_eq!(http_overview.songs[0].song_id, song_pub.id);
        assert_eq!(http_overview.songs[0].plays, 7);
        assert_eq!(http_overview.songs[1].song_id, song_hidden.id);
        assert!(http_overview.songs[1].is_hidden);
        assert_eq!(http_overview.songs[1].plays, 1);

        let http_song: CreatorSongAnalyticsResp = env
            .api
            .get(&format!(
                "/creator/analytics/song?song_id={}&range=7d",
                song_pub.id
            ))
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(http_song.song.song_id, song_pub.id);
        assert_eq!(http_song.summary.plays, 7);
        assert_eq!(http_song.summary.likes, 1);
        assert_eq!(http_song.summary.comments, 1);

        // Another user must NOT be able to view creator's song analytics.
        env.api.set_token(listener_a.token.access_token.clone());
        let err = env
            .api
            .get(&format!(
                "/creator/analytics/song?song_id={}&range=7d",
                song_pub.id
            ))
            .await
            .parse_resp::<CreatorSongAnalyticsResp>()
            .await
            .unwrap_err();
        assert_eq!(err.code, "not_found");
    })
    .await;
}

#[tokio::test]
async fn window_filtering_shanghai_midnight_and_historical_release_time() {
    with_test_environment(|mut env| async move {
        let creator = with_new_random_test_user(&mut env).await;
        let listener_a = with_new_random_test_user(&mut env).await;
        let listener_b = with_new_random_test_user(&mut env).await;
        let listener_c = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        let song_old_release = create_approved_song(
            &mut env,
            &creator.token.access_token,
            &contributor.token.access_token,
            "Classic 2016 Release",
        )
        .await;
        let song_private = create_approved_song(
            &mut env,
            &creator.token.access_token,
            &contributor.token.access_token,
            "Private Demo Track",
        )
        .await;

        let now = Utc::now();
        let today = shanghai_date(now);
        let d_40 = today.checked_sub_days(Days::new(40)).unwrap();
        let d_10 = today.checked_sub_days(Days::new(10)).unwrap();
        // Exact 7d window is [today - 6 ..= today].
        // `today - 7` at 23:59:59 CST (15:59:59 UTC) is OUTSIDE 7d;
        // `today - 6` at 00:00:00 CST (16:00:00 UTC) is INSIDE 7d.
        let d_7 = today.checked_sub_days(Days::new(7)).unwrap();
        let d_6 = today.checked_sub_days(Days::new(6)).unwrap();

        let ts_40 = shanghai_day_bounds(d_40).0 + Duration::hours(12);
        let ts_10 = shanghai_day_bounds(d_10).0 + Duration::hours(12);
        let ts_before_7d_midnight = shanghai_day_bounds(d_6).0 - Duration::seconds(1); // d_7 23:59:59+08
        let ts_at_7d_midnight = shanghai_day_bounds(d_6).0; // d_6 00:00:00+08
        let ts_today = shanghai_day_bounds(today).0 + Duration::minutes(10);

        // Backdate `release_time` to 2016 (user-entered historical date) while `create_time` is 45 days ago.
        let old_release = Utc.with_ymd_and_hms(2016, 1, 1, 0, 0, 0).unwrap();
        let created_45d_ago = shanghai_day_bounds(today.checked_sub_days(Days::new(45)).unwrap()).0;
        sqlx::query("UPDATE songs SET release_time = $1, create_time = $2 WHERE id = $3")
            .bind(old_release)
            .bind(created_45d_ago)
            .bind(song_old_release.id.0)
            .execute(&env.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE songs SET is_private = TRUE, create_time = $1 WHERE id = $2")
            .bind(created_45d_ago)
            .bind(song_private.id.0)
            .execute(&env.pool)
            .await
            .unwrap();

        // Seed plays across windows:
        // - 40d ago: 2 plays (outside 30d & 7d)
        // - 10d ago: 1 play (inside 30d, outside 7d)
        // - d_7 23:59:59 CST (1s before 7d start): 1 play (inside 30d, OUTSIDE 7d)
        // - d_6 00:00:00 CST (exact 7d start): 1 play (INSIDE 7d)
        // - today: 1 play on private song (INSIDE 7d)
        // Totals: 7d = 2, 30d = 4, all/lifetime = 6.
        SongDao::insert_plays(
            &env.pool,
            &[
                SongPlay {
                    id: 0,
                    song_id: song_old_release.id,
                    user_id: Some(listener_a.uid),
                    anonymous_uid: None,
                    create_time: ts_40,
                    source_type: None,
                    source_extra: None,
                },
                SongPlay {
                    id: 0,
                    song_id: song_old_release.id,
                    user_id: None,
                    anonymous_uid: Some(9001),
                    create_time: ts_40 + Duration::minutes(1),
                    source_type: Some("app.search".to_string()),
                    source_extra: Some(json!({ "trigger": "manual" })),
                },
                SongPlay {
                    id: 0,
                    song_id: song_old_release.id,
                    user_id: Some(listener_b.uid),
                    anonymous_uid: None,
                    create_time: ts_10,
                    source_type: Some("app.home.recommend".to_string()),
                    source_extra: Some(json!({ "trigger": "manual" })),
                },
                SongPlay {
                    id: 0,
                    song_id: song_old_release.id,
                    user_id: Some(listener_c.uid),
                    anonymous_uid: None,
                    create_time: ts_before_7d_midnight,
                    source_type: Some("app.home.hot_weekly".to_string()),
                    source_extra: Some(json!({ "trigger": "auto" })),
                },
                SongPlay {
                    id: 0,
                    song_id: song_old_release.id,
                    user_id: Some(listener_a.uid),
                    anonymous_uid: None,
                    create_time: ts_at_7d_midnight,
                    source_type: Some("app.home.recent".to_string()),
                    source_extra: Some(json!({ "trigger": "manual" })),
                },
                SongPlay {
                    id: 0,
                    song_id: song_private.id,
                    user_id: None,
                    anonymous_uid: Some(9002),
                    create_time: ts_today,
                    source_type: Some("app.user_space".to_string()),
                    source_extra: Some(json!({ "trigger": "auto" })),
                },
            ],
        )
        .await
        .unwrap();

        // Seed likes across windows: 40d ago (listener_c), 10d ago (listener_b), today (listener_a).
        // Totals: 7d = 1, 30d = 2, all/lifetime = 3.
        SongDao::insert_likes(
            &env.pool,
            &[
                SongLike {
                    song_id: song_old_release.id,
                    user_id: listener_c.uid,
                    playback_position_secs: None,
                    create_time: ts_40,
                },
                SongLike {
                    song_id: song_old_release.id,
                    user_id: listener_b.uid,
                    playback_position_secs: None,
                    create_time: ts_10,
                },
                SongLike {
                    song_id: song_old_release.id,
                    user_id: listener_a.uid,
                    playback_position_secs: None,
                    create_time: ts_today,
                },
            ],
        )
        .await
        .unwrap();

        // Seed comments across windows + 1 soft-deleted comment (must be excluded).
        // Totals: 7d = 1, 30d = 2, all/lifetime = 3.
        sqlx::query(
            r#"
            INSERT INTO comments (target_type, target_id, user_id, reply_to_uid, content, is_hidden, like_count, visible_reply_count, delete_time, create_time, update_time)
            VALUES
                ('song', $1, $2, $3, 'old comment', FALSE, 0, 0, NULL, $4, $4),
                ('song', $1, $2, $3, 'mid comment', FALSE, 0, 0, NULL, $5, $5),
                ('song', $1, $2, $3, 'recent comment', FALSE, 0, 0, NULL, $6, $6),
                ('song', $1, $2, $3, 'deleted comment', FALSE, 0, 0, $6, $6, $6)
            "#,
        )
        .bind(song_old_release.id.0)
        .bind(listener_a.uid.0)
        .bind(creator.uid.0)
        .bind(ts_40)
        .bind(ts_10)
        .bind(ts_today)
        .execute(&env.pool)
        .await
        .unwrap();

        let assert_windows = |ov7: &CreatorAnalyticsOverviewResp,
                              ov30: &CreatorAnalyticsOverviewResp,
                              ov_all: &CreatorAnalyticsOverviewResp| {
            // Private song included in total_songs, excluded from public_songs.
            assert_eq!(ov7.total_songs, 2);
            assert_eq!(ov7.public_songs, 1);

            // Strict window divergence: 7d (2) < 30d (4) < all (6), while lifetime == 6 everywhere!
            assert_eq!(ov7.summary.plays, 2);
            assert_eq!(ov7.summary.lifetime_plays, 6);
            assert_eq!(ov7.summary.unique_listeners, Some(2)); // listener_a + anon 9002
            assert_eq!(ov7.summary.likes, 1);
            assert_eq!(ov7.summary.lifetime_likes, 3);
            assert_eq!(ov7.summary.comments, 1);
            assert_eq!(ov7.summary.lifetime_comments, 3);

            // Verify UTC+8 midnight boundary on 7d trend: first day (d_6) has 1 play, today has 1 play.
            assert_eq!(ov7.trend.len(), 7);
            assert_eq!(ov7.trend[0].date, d_6.format("%Y-%m-%d").to_string());
            assert_eq!(ov7.trend[0].plays, 1);
            assert_eq!(ov7.trend.last().unwrap().plays, 1);
            assert_eq!(ov7.trend.iter().map(|p| p.plays).sum::<i64>(), 2);
            assert_eq!(ov7.channels.iter().map(|c| c.plays).sum::<i64>(), 2);
            assert_eq!(ov7.scenes.iter().map(|s| s.plays).sum::<i64>(), 2);

            // 30d includes d_7 23:59:59 CST and d_10, excludes d_40.
            assert_eq!(ov30.summary.plays, 4);
            assert_eq!(ov30.summary.lifetime_plays, 6);
            assert_eq!(ov30.summary.unique_listeners, Some(4)); // a, b, c + anon 9002
            assert_eq!(ov30.summary.likes, 2);
            assert_eq!(ov30.summary.lifetime_likes, 3);
            assert_eq!(ov30.summary.comments, 2);
            assert_eq!(ov30.summary.lifetime_comments, 3);
            let d7_str = d_7.format("%Y-%m-%d").to_string();
            let d7_pt = ov30.trend.iter().find(|p| p.date == d7_str).unwrap();
            assert_eq!(d7_pt.plays, 1);
            assert_eq!(ov30.trend.iter().map(|p| p.plays).sum::<i64>(), 4);

            // `all` includes d_40, returns None for UV, and does NOT stretch trend back to 2016 release_time!
            assert_eq!(ov_all.summary.plays, 6);
            assert_eq!(ov_all.summary.lifetime_plays, 6);
            assert_eq!(ov_all.summary.unique_listeners, None);
            assert_eq!(ov_all.summary.likes, 3);
            assert_eq!(ov_all.summary.comments, 3);
            assert_eq!(ov_all.granularity, "day");
            assert!(
                ov_all.trend.len() <= 50,
                "trend must be anchored to create_time (~45d), not 2016 release_time; got {} points",
                ov_all.trend.len()
            );
            assert_eq!(ov_all.trend.iter().map(|p| p.plays).sum::<i64>(), 6);
            assert_eq!(ov_all.channels.iter().map(|c| c.plays).sum::<i64>(), 6);
            assert_eq!(ov_all.scenes.iter().map(|s| s.plays).sum::<i64>(), 6);
        };

        // 1) Pure live path (before backfill).
        let live_7 = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::SevenDays, now).await.unwrap();
        let live_30 = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::ThirtyDays, now).await.unwrap();
        let live_all = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::All, now).await.unwrap();
        assert_windows(&live_7, &live_30, &live_all);

        // 2) After historical backfill (hybrid path must match live bit-for-bit across all 3 ranges).
        let plan = plan_backfill(&env.pool, None, None).await.unwrap().unwrap();
        apply_backfill(&env.pool, &plan).await.unwrap();

        let hyb_7 = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::SevenDays, now).await.unwrap();
        let hyb_30 = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::ThirtyDays, now).await.unwrap();
        let hyb_all = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::All, now).await.unwrap();
        assert_windows(&hyb_7, &hyb_30, &hyb_all);
        assert_eq!(hyb_7.trend, live_7.trend);
        assert_eq!(hyb_30.trend, live_30.trend);
        assert_eq!(hyb_all.trend, live_all.trend);
        assert_eq!(hyb_all.scenes, live_all.scenes);
    })
    .await;
}

#[tokio::test]
async fn partial_rollup_gap_and_idempotent_reconcile_rollup_parity() {
    with_test_environment(|mut env| async move {
        let creator = with_new_random_test_user(&mut env).await;
        let listener = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        let song = create_approved_song(
            &mut env,
            &creator.token.access_token,
            &contributor.token.access_token,
            "Rollup Gap Parity Track",
        )
        .await;

        let now = Utc::now();
        let today = shanghai_date(now);
        let d4 = today.checked_sub_days(Days::new(4)).unwrap();
        let d3 = today.checked_sub_days(Days::new(3)).unwrap();
        let d2 = today.checked_sub_days(Days::new(2)).unwrap();
        let d1 = today.checked_sub_days(Days::new(1)).unwrap();

        sqlx::query("UPDATE songs SET create_time = $1 WHERE id = $2")
            .bind(shanghai_day_bounds(d4).0 - Duration::hours(1))
            .bind(song.id.0)
            .execute(&env.pool)
            .await
            .unwrap();

        // Seed distinct play counts on every day: d4=1, d3=2, d2=3, d1=4, today=5 (total=15).
        let mut plays = Vec::new();
        for (date, count, source) in [
            (d4, 1, "app.home.recommend"),
            (d3, 2, "app.search"),
            (d2, 3, "web_preview.song_page"),
            (d1, 4, "app.playlist"),
            (today, 5, "app.home.creators"),
        ] {
            let base = shanghai_day_bounds(date).0 + Duration::minutes(15);
            for i in 0..count {
                plays.push(SongPlay {
                    id: 0,
                    song_id: song.id,
                    user_id: Some(listener.uid),
                    anonymous_uid: None,
                    create_time: base + Duration::minutes(i),
                    source_type: Some(source.to_string()),
                    source_extra: Some(json!({ "trigger": if i % 2 == 0 { "manual" } else { "auto" } })),
                });
            }
        }
        SongDao::insert_plays(&env.pool, &plays).await.unwrap();

        let live_7 = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::SevenDays, now).await.unwrap();
        let live_all = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::All, now).await.unwrap();
        assert_eq!(live_7.summary.plays, 15);
        assert_eq!(live_all.summary.plays, 15);

        // Roll up ONLY d4 and d2 (leaving d3 and d1 as unrolled gaps in the ledger!).
        creator_analytics::rollup_day(&env.pool, d4).await.unwrap();
        reconcile_and_rollup_day(&env.pool, d2).await.unwrap();

        let gapped_7 = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::SevenDays, now).await.unwrap();
        let gapped_all = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::All, now).await.unwrap();
        assert_eq!(gapped_7.summary.plays, 15);
        assert_eq!(gapped_7.summary.lifetime_plays, 15);
        assert_eq!(gapped_7.trend, live_7.trend);
        assert_eq!(gapped_7.scenes, live_7.scenes);
        assert_eq!(gapped_7.triggers, live_7.triggers);
        assert_eq!(gapped_all.summary.plays, 15);
        assert_eq!(gapped_all.trend, live_all.trend);
        assert_eq!(gapped_all.scenes, live_all.scenes);

        // Re-run reconcile_and_rollup_day twice on d2 to verify strict idempotency (zero duplication).
        reconcile_and_rollup_day(&env.pool, d2).await.unwrap();
        let idem_7 = creator_analytics::compute_overview(&env.pool, creator.uid, AnalyticsRange::SevenDays, now).await.unwrap();
        assert_eq!(idem_7.summary.plays, 15);
        assert_eq!(idem_7.summary.lifetime_plays, 15);
        assert_eq!(idem_7.trend, live_7.trend);
        assert_eq!(idem_7.scenes, live_7.scenes);
    })
    .await;
}

#[tokio::test]
async fn playlist_privacy_truncation_malformed_ids_song_isolation_and_auth() {
    with_test_environment(|mut env| async move {
        let creator = with_new_random_test_user(&mut env).await;
        let listener = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        let song_a = create_approved_song(
            &mut env,
            &creator.token.access_token,
            &contributor.token.access_token,
            "Song A Primary",
        )
        .await;
        let song_b = create_approved_song(
            &mut env,
            &creator.token.access_token,
            &contributor.token.access_token,
            "Song B Separate",
        )
        .await;

        let now = Utc::now();
        let today = shanghai_date(now);
        let ts = shanghai_day_bounds(today).0 + Duration::minutes(20);

        // Create 6 public non-hidden playlists, 1 private playlist, and 1 public-but-hidden playlist.
        let mut public_ids = Vec::new();
        for idx in 1..=6 {
            let pid = PlaylistDao::insert(
                &env.pool,
                &Playlist {
                    id: PlaylistId(0),
                    name: format!("Public Mix #{idx}"),
                    description: None,
                    user_id: listener.uid,
                    cover_url: None,
                    custom_cover: false,
                    is_public: true,
                    is_hidden: false,
                    create_time: now,
                    update_time: now,
                },
            )
            .await
            .unwrap();
            public_ids.push(pid);
        }
        let private_pl = PlaylistDao::insert(
            &env.pool,
            &Playlist {
                id: PlaylistId(0),
                name: "Private Secret".to_string(),
                description: None,
                user_id: listener.uid,
                cover_url: None,
                custom_cover: false,
                is_public: false,
                is_hidden: false,
                create_time: now,
                update_time: now,
            },
        )
        .await
        .unwrap();
        let hidden_pl = PlaylistDao::insert(
            &env.pool,
            &Playlist {
                id: PlaylistId(0),
                name: "Moderated Hidden".to_string(),
                description: None,
                user_id: listener.uid,
                cover_url: None,
                custom_cover: false,
                is_public: true,
                is_hidden: true,
                create_time: now,
                update_time: now,
            },
        )
        .await
        .unwrap();

        let mut plays = Vec::new();
        // 6 public playlists on song_a with play counts 6, 5, 4, 3, 2, 1 (total 21).
        for (i, pid) in public_ids.iter().enumerate() {
            let cnt = (6 - i) as i64;
            for j in 0..cnt {
                plays.push(SongPlay {
                    id: 0,
                    song_id: song_a.id,
                    user_id: Some(listener.uid),
                    anonymous_uid: None,
                    create_time: ts + Duration::seconds((i as i64) * 10 + j),
                    source_type: Some("app.playlist".to_string()),
                    source_extra: Some(json!({ "playlist_id": pid.0, "trigger": "manual" })),
                });
            }
        }
        // Private (2), hidden (3), deleted/non-existent id 99999999 (4) -> private_playlist_plays = 9.
        for (pid_raw, cnt) in [(private_pl.0, 2), (hidden_pl.0, 3), (99_999_999_i64, 4)] {
            for j in 0..cnt {
                plays.push(SongPlay {
                    id: 0,
                    song_id: song_a.id,
                    user_id: Some(listener.uid),
                    anonymous_uid: None,
                    create_time: ts + Duration::seconds(100 + j),
                    source_type: Some("app.playlist".to_string()),
                    source_extra: Some(json!({ "playlist_id": pid_raw, "trigger": "auto" })),
                });
            }
        }
        // Malformed + 20-digit BIGINT-overflow playlist_id values must NOT crash SQL!
        plays.push(SongPlay {
            id: 0,
            song_id: song_a.id,
            user_id: Some(listener.uid),
            anonymous_uid: None,
            create_time: ts + Duration::seconds(200),
            source_type: Some("app.playlist".to_string()),
            source_extra: Some(json!({ "playlist_id": "not-a-number" })),
        });
        plays.push(SongPlay {
            id: 0,
            song_id: song_a.id,
            user_id: Some(listener.uid),
            anonymous_uid: None,
            create_time: ts + Duration::seconds(201),
            source_type: Some("app.playlist".to_string()),
            source_extra: Some(json!({ "playlist_id": "99999999999999999999" })),
        });
        // Separate song_b plays (distinct channel/source) to prove single-song isolation.
        plays.push(SongPlay {
            id: 0,
            song_id: song_b.id,
            user_id: None,
            anonymous_uid: Some(5555),
            create_time: ts + Duration::seconds(300),
            source_type: Some("web_preview.song_page".to_string()),
            source_extra: Some(json!({ "referrer_kind": "search" })),
        });
        SongDao::insert_plays(&env.pool, &plays).await.unwrap();

        // 1) Unauthenticated calls must be rejected (401).
        env.api.clear_token();
        let unauth_ov = env.api.get("/creator/analytics/overview?range=7d").await;
        assert_eq!(unauth_ov.status(), reqwest::StatusCode::UNAUTHORIZED);
        let unauth_song = env
            .api
            .get(&format!("/creator/analytics/song?song_id={}&range=7d", song_a.id))
            .await;
        assert_eq!(unauth_song.status(), reqwest::StatusCode::UNAUTHORIZED);

        // 2) Authenticated song_a drilldown:
        //    - top_playlists capped at 5, sorted DESC (6, 5, 4, 3, 2); 6th public playlist NOT in private count.
        //    - private_playlist_plays == 9 (2 private + 3 hidden + 4 deleted).
        //    - zero leakage from song_b (no web_preview channel, no web_referrers, exact plays = 32).
        env.api.set_token(creator.token.access_token.clone());
        let song_a_resp: CreatorSongAnalyticsResp = env
            .api
            .get(&format!("/creator/analytics/song?song_id={}&range=7d", song_a.id))
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(song_a_resp.summary.plays, 32);
        assert_eq!(song_a_resp.top_playlists.len(), 5);
        assert_eq!(
            song_a_resp.top_playlists.iter().map(|p| p.plays).collect::<Vec<_>>(),
            vec![6, 5, 4, 3, 2]
        );
        assert!(song_a_resp.top_playlists.iter().all(|p| p.playlist_id != private_pl && p.playlist_id != hidden_pl));
        assert_eq!(song_a_resp.private_playlist_plays, 9);
        assert_eq!(song_a_resp.channels.len(), 1);
        assert_eq!(song_a_resp.channels[0].channel, "app");
        assert!(song_a_resp.web_referrers.is_empty());

        // 3) Range cache isolation on HTTP overview (`7d` has UV=Some(2), `all` has UV=None).
        let ov_7: CreatorAnalyticsOverviewResp = env
            .api
            .get("/creator/analytics/overview?range=7d")
            .await
            .parse_resp()
            .await
            .unwrap();
        let ov_all: CreatorAnalyticsOverviewResp = env
            .api
            .get("/creator/analytics/overview?range=all")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(ov_7.range, "7d");
        assert_eq!(ov_7.summary.plays, 33);
        assert_eq!(ov_7.summary.unique_listeners, Some(2));
        assert_eq!(ov_all.range, "all");
        assert_eq!(ov_all.summary.plays, 33);
        assert_eq!(ov_all.summary.unique_listeners, None);
    })
    .await;
}

#[tokio::test]
async fn song_analytics_rejects_non_positive_id() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        env.api.set_token(user.token.access_token.clone());

        let err = env
            .api
            .get("/creator/analytics/song?song_id=0&range=30d")
            .await
            .parse_resp::<CreatorSongAnalyticsResp>()
            .await
            .unwrap_err();
        assert_eq!(err.code, "not_found");
    })
    .await;
}
