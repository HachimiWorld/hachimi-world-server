mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::create_approved_song;
use crate::common::{assert_is_ok, with_test_environment, CommonParse, TestEnvironment};
use chrono::Utc;
use hachimi_world_server::db::song::{ISongDao, SongDao, SongId, SongPlay};
use hachimi_world_server::db::CrudDao;
use hachimi_world_server::service::song_play::{
    self, PlayActor, PlayChannel, PlayCooldown, PlaySourceSpec, RecordPlayOutcome, RecordPlayParams,
};
use hachimi_world_server::util::{self, redlock::RedLock};
use hachimi_world_server::web::routes::play_history::{CursorReq, CursorResp};
use hachimi_world_server::web::routes::song::{HotResp, PreviewPlayResp};
use redis::AsyncCommands;
use serde_json::json;

/// Producer-owned VRChat play source — defined outside `service::song_play` to verify decoupling.
struct VrcChartPlay {
    world: &'static str,
    slot: u8,
}

impl PlaySourceSpec for VrcChartPlay {
    fn channel(&self) -> PlayChannel {
        PlayChannel::Vrchat
    }

    fn scene(&self) -> &'static str {
        "chart"
    }

    fn extra(&self) -> Option<serde_json::Value> {
        Some(json!({ "world": self.world, "slot": self.slot }))
    }
}

struct VrcRandomPlay;

impl PlaySourceSpec for VrcRandomPlay {
    fn channel(&self) -> PlayChannel {
        PlayChannel::Vrchat
    }

    fn scene(&self) -> &'static str {
        "random"
    }
}

/// Producer-owned FM radio play source — defined outside `service::song_play`.
struct RadioChannelPlay {
    channel_id: i64,
}

impl PlaySourceSpec for RadioChannelPlay {
    fn channel(&self) -> PlayChannel {
        PlayChannel::Radio
    }

    fn scene(&self) -> &'static str {
        "channel"
    }

    fn extra(&self) -> Option<serde_json::Value> {
        Some(json!({ "channel_id": self.channel_id }))
    }
}

async fn setup_songs(
    env: &mut TestEnvironment,
    count: usize,
) -> (common::auth::TestUser, Vec<common::publish::ApprovedSong>) {
    let owner = with_new_random_test_user(env).await;
    let contributor = with_test_contributor_user(env).await;
    let owner_token = owner.token.access_token.clone();
    let contributor_token = contributor.token.access_token.clone();

    let mut songs = Vec::with_capacity(count);
    for i in 0..count {
        let song = create_approved_song(
            env,
            &owner_token,
            &contributor_token,
            &format!("Play Source Song {i}"),
        )
        .await;
        songs.push(song);
    }

    env.api.set_token(owner_token);
    (owner, songs)
}

#[tokio::test]
async fn test_touch_legacy_payload_backward_compat_and_cooldown() {
    with_test_environment(|mut env| async move {
        let (owner, songs) = setup_songs(&mut env, 1).await;
        let song = &songs[0];

        // Legacy client omits `source` and `source_extra`.
        assert_is_ok(env.api.post("/play_history/touch", &json!({ "song_id": song.id })).await)
            .await;

        let rows = SongDao::list_plays_by_song_id(&env.pool, song.id, 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].user_id, Some(owner.uid));
        assert_eq!(rows[0].anonymous_uid, None);
        assert_eq!(rows[0].source_type.as_deref(), Some("app.unknown"));
        assert_eq!(rows[0].source_extra, None);

        // User play history updated in the same transaction.
        let cursor: CursorResp = env
            .api
            .get_query("/play_history/cursor", &CursorReq { cursor: None, size: 10 })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(cursor.list.len(), 1);
        assert_eq!(cursor.list[0].song_info.id, song.id);

        // Touching the same song within 60s returns `cooldown` and does not insert a duplicate row.
        let err = env
            .api
            .post("/play_history/touch", &json!({ "song_id": song.id }))
            .await
            .parse_resp::<()>()
            .await
            .unwrap_err();
        assert_eq!(err.code, "cooldown");

        let rows = SongDao::list_plays_by_song_id(&env.pool, song.id, 10).await.unwrap();
        assert_eq!(rows.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn test_touch_fine_grained_sources_pruning_and_anti_spoofing() {
    with_test_environment(|mut env| async move {
        let (owner, songs) = setup_songs(&mut env, 4).await;

        // 1. Playlist source keeps `playlist_id` + `trigger`, prunes unrelated `moment_id` and unknown keys.
        assert_is_ok(
            env.api
                .post(
                    "/play_history/touch",
                    &json!({
                        "song_id": songs[0].id,
                        "source": "playlist",
                        "source_extra": {
                            "playlist_id": 42,
                            "moment_id": 999,
                            "trigger": "manual",
                            "evil_injected": "drop_me"
                        }
                    }),
                )
                .await,
        )
        .await;

        // 2. Spoofing a server-owned namespace degrades safely to `app.unknown` and strips entity IDs.
        assert_is_ok(
            env.api
                .post(
                    "/play_history/touch",
                    &json!({
                        "song_id": songs[1].id,
                        "source": "vrchat.chart",
                        "source_extra": { "playlist_id": 42 }
                    }),
                )
                .await,
        )
        .await;

        // 3. Multi-level app scene with auto trigger.
        assert_is_ok(
            env.api
                .post(
                    "/play_history/touch",
                    &json!({
                        "song_id": songs[2].id,
                        "source": "home.hot_weekly",
                        "source_extra": { "trigger": "auto" }
                    }),
                )
                .await,
        )
        .await;

        // 4. Queue scene with unrelated/invalid ID sanitizes `source_extra` to NULL.
        assert_is_ok(
            env.api
                .post(
                    "/play_history/touch",
                    &json!({
                        "song_id": songs[3].id,
                        "source": "queue",
                        "source_extra": { "playlist_id": 0 }
                    }),
                )
                .await,
        )
        .await;

        let p0 = SongDao::list_plays_by_song_id(&env.pool, songs[0].id, 10).await.unwrap();
        assert_eq!(p0[0].source_type.as_deref(), Some("app.playlist"));
        assert_eq!(p0[0].source_extra, Some(json!({ "playlist_id": 42, "trigger": "manual" })));

        let p1 = SongDao::list_plays_by_song_id(&env.pool, songs[1].id, 10).await.unwrap();
        assert_eq!(p1[0].source_type.as_deref(), Some("app.unknown"));
        assert_eq!(p1[0].source_extra, None);

        let p2 = SongDao::list_plays_by_song_id(&env.pool, songs[2].id, 10).await.unwrap();
        assert_eq!(p2[0].source_type.as_deref(), Some("app.home.hot_weekly"));
        assert_eq!(p2[0].source_extra, Some(json!({ "trigger": "auto" })));

        let p3 = SongDao::list_plays_by_song_id(&env.pool, songs[3].id, 10).await.unwrap();
        assert_eq!(p3[0].source_type.as_deref(), Some("app.queue"));
        assert_eq!(p3[0].source_extra, None);

        // Both DAO cursor methods read all columns cleanly.
        let cursor_rows = SongDao::cursor_plays(
            &env.pool,
            owner.uid,
            Utc::now() + chrono::TimeDelta::seconds(5),
            10,
        )
        .await
        .unwrap();
        assert_eq!(cursor_rows.len(), 4);

        let distinct_rows = SongDao::cursor_plays_distinct_latest(
            &env.pool,
            owner.uid,
            Utc::now() + chrono::TimeDelta::seconds(5),
            10,
        )
        .await
        .unwrap();
        assert_eq!(distinct_rows.len(), 4);

        // Prefix query aggregates all `app.*` plays cleanly.
        let app_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM song_plays WHERE user_id = $1 AND source_type LIKE 'app.%'",
        )
        .bind(owner.uid.0)
        .fetch_one(&env.pool)
        .await
        .unwrap();
        assert_eq!(app_count, 4);
    })
    .await;
}

#[tokio::test]
async fn test_touch_anonymous_with_source_and_cooldown() {
    with_test_environment(|mut env| async move {
        let (_owner, songs) = setup_songs(&mut env, 1).await;
        let song = &songs[0];

        env.api.clear_token();

        let resp = env
            .api
            .post_raw("/play_history/touch_anonymous")
            .header("X-Real-IP", "203.0.113.10")
            .json(&json!({
                "song_id": song.id,
                "source": "share",
                "source_extra": { "trigger": "manual" }
            }))
            .send()
            .await
            .unwrap();
        assert_is_ok(resp).await;

        let rows = SongDao::list_plays_by_song_id(&env.pool, song.id, 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].user_id, None);
        assert!(rows[0].anonymous_uid.is_some());
        assert_eq!(rows[0].source_type.as_deref(), Some("app.share"));
        assert_eq!(rows[0].source_extra, Some(json!({ "trigger": "manual" })));

        // Cooldown enforced for the same IP + song.
        let err = env
            .api
            .post_raw("/play_history/touch_anonymous")
            .header("X-Real-IP", "203.0.113.10")
            .json(&json!({ "song_id": song.id, "source": "share" }))
            .send()
            .await
            .unwrap()
            .parse_resp::<()>()
            .await
            .unwrap_err();
        assert_eq!(err.code, "cooldown");
    })
    .await;
}

#[tokio::test]
async fn test_internal_record_play_vrchat_radio_and_weekly_hot_all_sources() {
    with_test_environment(|mut env| async move {
        let (_owner, songs) = setup_songs(&mut env, 2).await;
        let song_vrc = &songs[0];
        let song_legacy = &songs[1];

        let first = song_play::record_play(
            &mut env.redis,
            &env.pool,
            RecordPlayParams {
                song_id: song_vrc.id,
                actor: PlayActor::None,
                source: VrcChartPlay {
                    world: "hachimi_vinyl_lounge",
                    slot: 0,
                },
                cooldown: Some(PlayCooldown::scoped(
                    "vrchat",
                    "hachimi_vinyl_lounge",
                    song_vrc.id,
                    1800,
                )),
                update_user_history: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(first, RecordPlayOutcome::Recorded);

        // Repeated call within VRChat 30-min cooldown is skipped silently.
        let second = song_play::record_play(
            &mut env.redis,
            &env.pool,
            RecordPlayParams {
                song_id: song_vrc.id,
                actor: PlayActor::None,
                source: VrcChartPlay {
                    world: "hachimi_vinyl_lounge",
                    slot: 0,
                },
                cooldown: Some(PlayCooldown::scoped(
                    "vrchat",
                    "hachimi_vinyl_lounge",
                    song_vrc.id,
                    1800,
                )),
                update_user_history: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(second, RecordPlayOutcome::CooldownSkipped);

        // FM radio uses its own scope and records independently.
        let radio = song_play::record_play(
            &mut env.redis,
            &env.pool,
            RecordPlayParams {
                song_id: song_vrc.id,
                actor: PlayActor::None,
                source: RadioChannelPlay { channel_id: 1 },
                cooldown: Some(PlayCooldown::scoped("radio", "ch:1", song_vrc.id, 900)),
                update_user_history: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(radio, RecordPlayOutcome::Recorded);

        // Legacy NULL row continues to coexist with new rows.
        SongDao::insert_plays(
            &env.pool,
            &[SongPlay {
                id: 0,
                song_id: song_legacy.id,
                user_id: None,
                anonymous_uid: Some(999),
                create_time: Utc::now(),
                source_type: None,
                source_extra: None,
            }],
        )
        .await
        .unwrap();

        let vrc_rows = SongDao::list_plays_by_song_id(&env.pool, song_vrc.id, 10).await.unwrap();
        assert_eq!(vrc_rows.len(), 2);
        assert_eq!(vrc_rows[0].source_type.as_deref(), Some("radio.channel"));
        assert_eq!(vrc_rows[0].source_extra, Some(json!({ "channel_id": 1 })));
        assert_eq!(vrc_rows[1].source_type.as_deref(), Some("vrchat.chart"));
        assert_eq!(
            vrc_rows[1].source_extra,
            Some(json!({ "world": "hachimi_vinyl_lounge", "slot": 0 }))
        );

        // Weekly hot songs retains all sources (NULL + vrchat.* + radio.*).
        let hot: HotResp = env.api.get("/song/hot/weekly").await.parse_resp().await.unwrap();
        let hot_ids: Vec<_> = hot.songs.iter().map(|s| s.id).collect();
        assert!(hot_ids.contains(&song_vrc.id));
        assert!(hot_ids.contains(&song_legacy.id));
    })
    .await;
}

#[tokio::test]
async fn test_get_play_count_uses_plays_cache_without_polluting_likes() {
    with_test_environment(|mut env| async move {
        let (_owner, songs) = setup_songs(&mut env, 1).await;
        let song = &songs[0];

        // Record two plays directly without cooldown.
        for _ in 0..2 {
            let outcome = song_play::record_play(
                &mut env.redis,
                &env.pool,
                RecordPlayParams {
                    song_id: song.id,
                    actor: PlayActor::None,
                    source: VrcRandomPlay,
                    cooldown: None,
                    update_user_history: false,
                },
            )
            .await
            .unwrap();
            assert_eq!(outcome, RecordPlayOutcome::Recorded);
        }

        // Seed likes cache with a sentinel value to ensure `get_play_count` never overwrites it.
        let likes_key = format!("song:likes:{}", song.id);
        let plays_key = format!("song:plays:{}", song.id);
        let _: () = env.redis.set_ex(&likes_key, 99_i64, 300).await.unwrap();

        let red_lock = RedLock::new(env.redis.clone()).unwrap();
        let count = song_play::get_play_count(&mut env.redis, &red_lock, &env.pool, song.id)
            .await
            .ok()
            .expect("get_play_count should succeed");
        assert_eq!(count, 2);

        let cached_plays: Option<i64> = env.redis.get(&plays_key).await.unwrap();
        let cached_likes: Option<i64> = env.redis.get(&likes_key).await.unwrap();
        assert_eq!(cached_plays, Some(2));
        assert_eq!(cached_likes, Some(99));

        // Insert a 3rd play in DB; `get_play_count` should serve the cached value `2`.
        SongDao::insert_plays(
            &env.pool,
            &[SongPlay {
                id: 0,
                song_id: song.id,
                user_id: None,
                anonymous_uid: None,
                create_time: Utc::now(),
                source_type: Some("vrchat.random".to_string()),
                source_extra: None,
            }],
        )
        .await
        .unwrap();

        let cached_again = song_play::get_play_count(&mut env.redis, &red_lock, &env.pool, song.id)
            .await
            .ok()
            .expect("get_play_count cache hit should succeed");
        assert_eq!(cached_again, 2);
    })
    .await;
}

#[tokio::test]
async fn test_web_preview_play_records_source_referrer_and_sanitizes_raw_urls() {
    with_test_environment(|mut env| async move {
        let (_owner, songs) = setup_songs(&mut env, 3).await;
        env.api.clear_token();

        let ip = "203.0.113.10";
        let expected_anon_uid = util::convert_ip_to_anonymous_uid(ip).unwrap();

        // 1. Valid closed referrer_kind + spoofed channel/source fields ignored by ACL.
        let resp: PreviewPlayResp = env
            .api
            .post_raw("/song/preview_play")
            .header("X-Real-IP", ip)
            .json(&json!({
                "song_id": songs[0].id,
                "referrer_kind": "search",
                "channel": "vrchat",
                "source": "app.playlist"
            }))
            .send()
            .await
            .unwrap()
            .parse_resp()
            .await
            .unwrap();
        assert!(resp.recorded);

        // 2. Omitted referrer_kind leaves `source_extra` as NULL.
        let resp: PreviewPlayResp = env
            .api
            .post_raw("/song/preview_play")
            .header("X-Real-IP", ip)
            .json(&json!({ "song_id": songs[1].id }))
            .send()
            .await
            .unwrap()
            .parse_resp()
            .await
            .unwrap();
        assert!(resp.recorded);

        // 3. Raw URL or unknown referrer_kind normalizes to `other`, never storing the URL.
        let resp: PreviewPlayResp = env
            .api
            .post_raw("/song/preview_play")
            .header("X-Real-IP", ip)
            .json(&json!({
                "song_id": songs[2].id,
                "referrer_kind": "https://evil.com/leak?token=secret"
            }))
            .send()
            .await
            .unwrap()
            .parse_resp()
            .await
            .unwrap();
        assert!(resp.recorded);

        let p0 = SongDao::list_plays_by_song_id(&env.pool, songs[0].id, 10).await.unwrap();
        assert_eq!(p0.len(), 1);
        assert_eq!(p0[0].user_id, None);
        assert_eq!(p0[0].anonymous_uid, Some(expected_anon_uid));
        assert_eq!(p0[0].source_type.as_deref(), Some("web_preview.song_page"));
        assert_eq!(p0[0].source_extra, Some(json!({ "referrer_kind": "search" })));

        let p1 = SongDao::list_plays_by_song_id(&env.pool, songs[1].id, 10).await.unwrap();
        assert_eq!(p1.len(), 1);
        assert_eq!(p1[0].source_type.as_deref(), Some("web_preview.song_page"));
        assert_eq!(p1[0].source_extra, None);

        let p2 = SongDao::list_plays_by_song_id(&env.pool, songs[2].id, 10).await.unwrap();
        assert_eq!(p2.len(), 1);
        assert_eq!(p2[0].source_type.as_deref(), Some("web_preview.song_page"));
        assert_eq!(p2[0].source_extra, Some(json!({ "referrer_kind": "other" })));
    })
    .await;
}

#[tokio::test]
async fn test_web_preview_play_cooldown_is_300s_and_isolated_from_app_touch_anonymous() {
    with_test_environment(|mut env| async move {
        let (_owner, songs) = setup_songs(&mut env, 2).await;
        env.api.clear_token();

        let ip_a = "203.0.113.50";
        let ip_b = "203.0.113.51";
        let anon_a = util::convert_ip_to_anonymous_uid(ip_a).unwrap();

        // First web preview play records and sets 300s scoped Redis cooldown.
        let first: PreviewPlayResp = env
            .api
            .post_raw("/song/preview_play")
            .header("X-Real-IP", ip_a)
            .json(&json!({ "song_id": songs[0].id, "referrer_kind": "bilibili" }))
            .send()
            .await
            .unwrap()
            .parse_resp()
            .await
            .unwrap();
        assert!(first.recorded);

        let cd_key = format!("play:cooldown:web_preview:{}:{}", anon_a, songs[0].id);
        let ttl: i64 = env.redis.ttl(&cd_key).await.unwrap();
        assert!((250..=300).contains(&ttl), "unexpected cooldown ttl={ttl}");

        // Second web preview play within 300s returns ok=true with recorded=false, no duplicate row.
        let second: PreviewPlayResp = env
            .api
            .post_raw("/song/preview_play")
            .header("X-Real-IP", ip_a)
            .json(&json!({ "song_id": songs[0].id, "referrer_kind": "bilibili" }))
            .send()
            .await
            .unwrap()
            .parse_resp()
            .await
            .unwrap();
        assert!(!second.recorded);

        // App /play_history/touch_anonymous from the same IP + song is unaffected by web_preview cooldown.
        let app_resp = env
            .api
            .post_raw("/play_history/touch_anonymous")
            .header("X-Real-IP", ip_a)
            .json(&json!({ "song_id": songs[0].id, "source": "share" }))
            .send()
            .await
            .unwrap();
        assert_is_ok(app_resp).await;

        // Different IP records web_preview independently.
        let other_ip: PreviewPlayResp = env
            .api
            .post_raw("/song/preview_play")
            .header("X-Real-IP", ip_b)
            .json(&json!({ "song_id": songs[0].id, "referrer_kind": "social" }))
            .send()
            .await
            .unwrap()
            .parse_resp()
            .await
            .unwrap();
        assert!(other_ip.recorded);

        let rows_0 = SongDao::list_plays_by_song_id(&env.pool, songs[0].id, 10).await.unwrap();
        assert_eq!(rows_0.len(), 3);

        // Reverse direction: App touch_anonymous cooldown does not block web_preview on songs[1].
        assert_is_ok(
            env.api
                .post_raw("/play_history/touch_anonymous")
                .header("X-Real-IP", ip_a)
                .json(&json!({ "song_id": songs[1].id, "source": "share" }))
                .send()
                .await
                .unwrap(),
        )
        .await;
        let app_cd = env
            .api
            .post_raw("/play_history/touch_anonymous")
            .header("X-Real-IP", ip_a)
            .json(&json!({ "song_id": songs[1].id, "source": "share" }))
            .send()
            .await
            .unwrap()
            .parse_resp::<()>()
            .await
            .unwrap_err();
        assert_eq!(app_cd.code, "cooldown");

        let preview_after_app: PreviewPlayResp = env
            .api
            .post_raw("/song/preview_play")
            .header("X-Real-IP", ip_a)
            .json(&json!({ "song_id": songs[1].id, "referrer_kind": "direct" }))
            .send()
            .await
            .unwrap()
            .parse_resp()
            .await
            .unwrap();
        assert!(preview_after_app.recorded);
    })
    .await;
}

#[tokio::test]
async fn test_web_preview_play_rejects_missing_hidden_and_private_songs() {
    with_test_environment(|mut env| async move {
        let (_owner, songs) = setup_songs(&mut env, 2).await;
        let hidden_id = songs[0].id;
        let private_id = songs[1].id;

        let mut tx = env.pool.begin().await.unwrap();
        hachimi_world_server::service::song::set_hidden(&mut tx, hidden_id, true)
            .await
            .unwrap();
        let mut priv_song = SongDao::get_by_id(&mut *tx, private_id).await.unwrap().unwrap();
        priv_song.is_private = true;
        SongDao::update_by_id(&mut *tx, &priv_song).await.unwrap();
        tx.commit().await.unwrap();

        env.api.clear_token();
        let ip = "203.0.113.77";
        let anon_uid = util::convert_ip_to_anonymous_uid(ip).unwrap();

        for bad_id in [SongId(0), SongId(-1), SongId(999_999_999), hidden_id, private_id] {
            let err = env
                .api
                .post_raw("/song/preview_play")
                .header("X-Real-IP", ip)
                .json(&json!({ "song_id": bad_id, "referrer_kind": "direct" }))
                .send()
                .await
                .unwrap()
                .parse_resp::<PreviewPlayResp>()
                .await
                .unwrap_err();
            assert_eq!(err.code, "not_found", "song_id={bad_id:?}");

            let cd_key = format!("play:cooldown:web_preview:{}:{}", anon_uid, bad_id);
            let exists: bool = env.redis.exists(&cd_key).await.unwrap();
            assert!(!exists, "cooldown key should not exist for rejected song_id={bad_id:?}");
        }

        assert!(SongDao::list_plays_by_song_id(&env.pool, hidden_id, 10)
            .await
            .unwrap()
            .is_empty());
        assert!(SongDao::list_plays_by_song_id(&env.pool, private_id, 10)
            .await
            .unwrap()
            .is_empty());
    })
    .await;
}

#[tokio::test]
async fn test_web_preview_play_does_not_pollute_dau_anonymous_and_counts_in_plays() {
    with_test_environment(|mut env| async move {
        let (_owner, songs) = setup_songs(&mut env, 2).await;
        env.api.clear_token();

        let resp: PreviewPlayResp = env
            .api
            .post_raw("/song/preview_play")
            .header("X-Real-IP", "198.51.100.7")
            .json(&json!({ "song_id": songs[0].id, "referrer_kind": "other" }))
            .send()
            .await
            .unwrap()
            .parse_resp()
            .await
            .unwrap();
        assert!(resp.recorded);

        // Must NOT touch `dau_anonymous:hll:*`.
        let hll_keys: Vec<String> = env.redis.keys("dau_anonymous:hll:*").await.unwrap();
        assert!(hll_keys.is_empty(), "web preview must not write dau_anonymous:hll: {hll_keys:?}");

        // Play count and weekly hot ranking naturally include `web_preview.song_page`.
        let red_lock = RedLock::new(env.redis.clone()).unwrap();
        let count = song_play::get_play_count(&mut env.redis, &red_lock, &env.pool, songs[0].id)
            .await
            .ok()
            .unwrap();
        assert_eq!(count, 1);

        let hot: HotResp = env.api.get("/song/hot/weekly").await.parse_resp().await.unwrap();
        assert!(hot.songs.iter().any(|s| s.id == songs[0].id));

        // App /play_history/touch_anonymous records only its own IP in `dau_anonymous:hll`.
        assert_is_ok(
            env.api
                .post_raw("/play_history/touch_anonymous")
                .header("X-Real-IP", "198.51.100.8")
                .json(&json!({ "song_id": songs[1].id, "source": "share" }))
                .send()
                .await
                .unwrap(),
        )
        .await;
        let hll_keys: Vec<String> = env.redis.keys("dau_anonymous:hll:*").await.unwrap();
        assert_eq!(hll_keys.len(), 1);
        let daau_count: i64 = env.redis.pfcount(&hll_keys[0]).await.unwrap();
        assert_eq!(daau_count, 1);
    })
    .await;
}
