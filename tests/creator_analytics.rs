mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::create_approved_song;
use crate::common::{CommonParse, with_test_environment};
use chrono::{Days, Duration, Utc};
use hachimi_world_server::db::CrudDao;
use hachimi_world_server::db::playlist::{Playlist, PlaylistDao, PlaylistId};
use hachimi_world_server::db::song::{ISongDao, SongDao, SongLike, SongPlay};
use hachimi_world_server::mig::creator_play_stats_backfill::{apply_backfill, plan_backfill};
use hachimi_world_server::service::analytics::{shanghai_date, shanghai_day_bounds};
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
