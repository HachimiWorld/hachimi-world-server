mod common;

use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;
use hachimi_world_server::db::song::{ISongDao, Song, SongDao, SongId, SongPlay};
use hachimi_world_server::db::CrudDao;
use hachimi_world_server::service::vrc::VrcCfg;
use redis::AsyncCommands;
use reqwest::header::{CACHE_CONTROL, LOCATION};
use reqwest::redirect::Policy;
use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::{with_test_environment_with, TestEnvironment, TestOptions};

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap()
}

async fn wait_for_play_count(
    pool: &sqlx::PgPool,
    song_id: SongId,
    expected: usize,
) -> Vec<hachimi_world_server::db::song::SongPlay> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let plays = SongDao::list_plays_by_song_id(pool, song_id, 10)
            .await
            .unwrap();
        if plays.len() == expected || tokio::time::Instant::now() >= deadline {
            return plays;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn seed_song(
    env: &TestEnvironment,
    uploader_uid: hachimi_world_server::db::user::UserId,
    idx: usize,
    ext: &str,
    explicit: Option<bool>,
    is_hidden: bool,
    gain: Option<f32>,
) -> (SongId, Bytes) {
    seed_song_with_visibility(env, uploader_uid, idx, ext, explicit, false, is_hidden, gain).await
}

async fn seed_song_with_visibility(
    env: &TestEnvironment,
    uploader_uid: hachimi_world_server::db::user::UserId,
    idx: usize,
    ext: &str,
    explicit: Option<bool>,
    is_private: bool,
    is_hidden: bool,
    gain: Option<f32>,
) -> (SongId, Bytes) {
    let cover_key = format!("images/cover/vrc_test_{idx}.webp");
    let jpeg_key = format!("{cover_key}.jpg");
    let jpeg_bytes = Bytes::from(format!("MOCK_JPEG_BYTES_{idx}"));
    env.file_host.upload(jpeg_bytes.clone(), &jpeg_key).await.unwrap();

    let now = Utc::now();
    let song = Song {
        id: SongId(0),
        display_id: format!("JM-VRC-{idx:03}"),
        title: format!("VRC Song {idx}"),
        subtitle: String::new(),
        description: String::new(),
        artist: String::new(),
        file_url: format!("https://mock-file-host/songs/vrc_test_{idx}.{ext}"),
        cover_art_url: format!("https://mock-file-host/{cover_key}"),
        lyrics: String::new(),
        duration_seconds: 180 + idx as i32,
        uploader_uid,
        creation_type: 1,
        play_count: 100 + idx as i64,
        like_count: 10 + idx as i64,
        is_private,
        is_hidden,
        release_time: now,
        create_time: now,
        update_time: now,
        explicit,
        gain,
    };
    let id = SongDao::insert(&env.pool, &song).await.unwrap();
    (id, jpeg_bytes)
}

#[tokio::test]
async fn test_vrc_channels_ring_buffer_covers_and_play_attribution() {
    let opts = TestOptions {
        vrc_cfg: Some(VrcCfg {
            channel_refresh_cooldown_secs: 0,
            channel_bank_min_residency_secs: 0,
            ..VrcCfg::default()
        }),
        ..Default::default()
    };

    with_test_environment_with(opts, |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let mut seeded_covers = std::collections::HashMap::new();
        for i in 0..6 {
            let (id, jpeg) = seed_song(&env, user.uid, i, "mp3", None, false, Some(-6.5 - i as f32)).await;
            seeded_covers.insert(id, jpeg);
        }
        // Ineligible tracks that must be filtered out: FLAC (mp3_only=true), explicit, hidden, private.
        seed_song(&env, user.uid, 100, "flac", None, false, Some(-5.0)).await;
        seed_song(&env, user.uid, 101, "mp3", Some(true), false, Some(-5.0)).await;
        seed_song(&env, user.uid, 102, "mp3", None, true, Some(-5.0)).await;
        seed_song_with_visibility(&env, user.uid, 103, "mp3", None, true, false, Some(-5.0)).await;

        let client = no_redirect_client();
        let base = env.api.base_url().to_string();

        // Validation guardrails: unknown world, channel, version must return 400.
        assert_eq!(
            client
                .get(format!("{base}/api/vrc/channels?world=attacker_slug"))
                .header("X-Real-IP", "203.0.113.10")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .get(format!("{base}/api/vrc/channel/list?world=vinyl_lounge&channel=chart"))
                .header("X-Real-IP", "203.0.113.10")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .get(format!("{base}/api/vrc/channels?world=vinyl_lounge&v=9"))
                .header("X-Real-IP", "203.0.113.10")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );

        // Channel catalog lists hot/recommend/recent.
        let channels_resp: Value = client
            .get(format!("{base}/api/vrc/channels?world=vinyl_lounge&v=1"))
            .header("X-Real-IP", "203.0.113.10")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(channels_resp["world"], "vinyl_lounge");
        assert_eq!(channels_resp["channels"].as_array().unwrap().len(), 3);

        // Cold list initializes bank `a` (offset 0), filters out ineligible tracks, and copies R2 covers.
        let list_a_resp = client
            .get(format!("{base}/api/vrc/channel/list?world=vinyl_lounge&channel=hot"))
            .header("X-Real-IP", "203.0.113.10")
            .send()
            .await
            .unwrap();
        assert_eq!(list_a_resp.status(), StatusCode::OK);
        assert_eq!(list_a_resp.headers().get(CACHE_CONTROL).unwrap(), "no-store");
        let list_a: Value = list_a_resp.json().await.unwrap();
        assert_eq!(list_a["buffer"], "a");
        assert_eq!(list_a["buffer_offset"], 0);
        assert_eq!(list_a["list_rev"], 1);
        let items_a = list_a["items"].as_array().unwrap();
        assert_eq!(items_a.len(), 6);
        assert!(items_a[0].get("replay_gain").is_some());
        assert!(items_a[0].get("gain_db").is_none());
        assert!(items_a[0].get("gain").is_none());

        let first_song_id = SongId(items_a[0]["id"].as_i64().unwrap());
        let copied_a = env
            .file_host
            .download("vrc/vinyl_lounge/channel/hot/slot-0.jpg")
            .await
            .expect("Method 1 CopyObject should materialize bank a slot-0 cover");
        assert_eq!(copied_a, seeded_covers[&first_song_id]);

        // Allow RedLock's async Drop thread to finish releasing the cold-init lock before refresh.
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Refresh rotates to bank `b` (offset 20, rev 2), sends X-Robots-Tag, and copies bank b covers.
        let list_b_raw = client
            .get(format!("{base}/api/vrc/channel/refresh?world=vinyl_lounge&channel=hot"))
            .header("X-Real-IP", "203.0.113.10")
            .send()
            .await
            .unwrap();
        assert_eq!(
            list_b_raw.headers().get("x-robots-tag").unwrap(),
            "noindex, nofollow"
        );
        let list_b: Value = list_b_raw.json().await.unwrap();
        assert_eq!(list_b["buffer"], "b");
        assert_eq!(list_b["buffer_offset"], 20);
        assert_eq!(list_b["list_rev"], 2);
        assert_eq!(list_b["refreshed"], true);
        let bank_b_song_id = SongId(list_b["items"][0]["id"].as_i64().unwrap());
        let copied_b = env
            .file_host
            .download("vrc/vinyl_lounge/channel/hot/slot-20.jpg")
            .await
            .expect("Method 1 CopyObject should materialize bank b slot-20 cover");
        assert_eq!(copied_b, seeded_covers[&bank_b_song_id]);

        // Unpopulated bank `d` (slot=60) falls back cleanly instead of returning 404.
        let fallback_audio = client
            .head(format!("{base}/api/vrc/channel/audio?world=vinyl_lounge&channel=hot&slot=60"))
            .header("X-Real-IP", "203.0.113.10")
            .send()
            .await
            .unwrap();
        assert_eq!(fallback_audio.status(), StatusCode::FOUND);

        // HEAD probe on slot 20 must return 302 but must NOT record a song play.
        let head_resp = client
            .head(format!("{base}/api/vrc/channel/audio?world=vinyl_lounge&channel=hot&slot=20"))
            .header("X-Real-IP", "203.0.113.10")
            .send()
            .await
            .unwrap();
        assert_eq!(head_resp.status(), StatusCode::FOUND);
        assert!(head_resp
            .headers()
            .get(LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("https://mock-file-host/songs/vrc_test_"));
        tokio::time::sleep(Duration::from_millis(120)).await;
        let plays_after_head = SongDao::list_plays_by_song_id(&env.pool, bank_b_song_id, 10)
            .await
            .unwrap();
        assert!(plays_after_head.is_empty(), "HEAD must not record plays");

        // GET records exactly 1 vrchat.channel.hot play; second GET from same IP hits cooldown.
        for _ in 0..2 {
            let get_resp = client
                .get(format!("{base}/api/vrc/channel/audio?world=vinyl_lounge&channel=hot&slot=20"))
                .header("X-Real-IP", "203.0.113.10")
                .send()
                .await
                .unwrap();
            assert_eq!(get_resp.status(), StatusCode::FOUND);
            assert_eq!(get_resp.headers().get(CACHE_CONTROL).unwrap(), "no-store");
        }
        let plays = wait_for_play_count(&env.pool, bank_b_song_id, 1).await;
        assert_eq!(plays.len(), 1);
        assert_eq!(plays[0].source_type.as_deref(), Some("vrchat.channel.hot"));
        assert_eq!(
            plays[0].source_extra,
            Some(json!({ "world": "vinyl_lounge", "slot": 20 }))
        );

        // Verify isolated dau_vrchat HLL was written and App dau_anonymous was untouched.
        let today = Utc::now().date_naive();
        let vrc_dau: i64 = env
            .redis
            .pfcount(format!("dau_vrchat:hll:vinyl_lounge:{today}"))
            .await
            .unwrap();
        assert_eq!(vrc_dau, 1);
        let app_dau: i64 = env
            .redis
            .pfcount(format!("dau_anonymous:hll:{today}"))
            .await
            .unwrap();
        assert_eq!(app_dau, 0);

        // Different IP records a second play.
        let resp2 = client
            .get(format!("{base}/api/vrc/channel/audio?world=vinyl_lounge&channel=hot&slot=20"))
            .header("X-Real-IP", "203.0.113.11")
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::FOUND);
        let plays2 = wait_for_play_count(&env.pool, bank_b_song_id, 2).await;
        assert_eq!(plays2.len(), 2);
    })
    .await;
}

#[tokio::test]
async fn test_vrc_random_slots_lease_dedup_and_cold_audio_fallback() {
    with_test_environment_with(TestOptions::default(), |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let mut covers = std::collections::HashMap::new();
        for i in 0..5 {
            let (id, jpeg) = seed_song(&env, user.uid, i, "mp3", None, false, Some(-8.0)).await;
            covers.insert(id, jpeg);
        }

        let client = no_redirect_client();
        let base = env.api.base_url().to_string();

        // Cold audio request on unbound slot 3 auto-binds instead of 404.
        let cold_audio = client
            .get(format!("{base}/api/vrc/random/audio?world=vinyl_lounge&slot=3"))
            .header("X-Real-IP", "198.51.100.5")
            .send()
            .await
            .unwrap();
        assert_eq!(cold_audio.status(), StatusCode::FOUND);
        assert!(env
            .file_host
            .exists("vrc/vinyl_lounge/random/slot-3.jpg")
            .await
            .unwrap());

        // First /random/next on slot 0 draws fresh; immediate repeat hits 45s lease (`reused=true`).
        let r0_first: Value = client
            .get(format!("{base}/api/vrc/random/next?world=vinyl_lounge&slot=0"))
            .header("X-Real-IP", "198.51.100.5")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r0_first["reused"], false);
        assert_eq!(r0_first["slot"], 0);
        let song0 = SongId(r0_first["id"].as_i64().unwrap());
        let cover0 = env
            .file_host
            .download("vrc/vinyl_lounge/random/slot-0.jpg")
            .await
            .unwrap();
        assert_eq!(cover0, covers[&song0]);

        let r0_second: Value = client
            .get(format!("{base}/api/vrc/random/next?world=vinyl_lounge&slot=0"))
            .header("X-Real-IP", "198.51.100.5")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r0_second["reused"], true);
        assert_eq!(r0_second["id"], r0_first["id"]);

        // Slot 1 draws a distinct song from slot 0.
        let r1: Value = client
            .get(format!("{base}/api/vrc/random/next?world=vinyl_lounge&slot=1"))
            .header("X-Real-IP", "198.51.100.5")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_ne!(r1["id"], r0_first["id"]);

        // Out-of-bounds slot returns 400.
        assert_eq!(
            client
                .get(format!("{base}/api/vrc/random/next?world=vinyl_lounge&slot=8"))
                .header("X-Real-IP", "198.51.100.5")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    })
    .await;
}

#[tokio::test]
async fn test_vrc_queue_alloc_pin_isolation_rotation_and_rate_limit() {
    let opts = TestOptions {
        vrc_cfg: Some(VrcCfg {
            queue_alloc_limit_per_window: 2,
            queue_advance_cooldown_secs: 0,
            ..VrcCfg::default()
        }),
        ..Default::default()
    };

    with_test_environment_with(opts, |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let (song1_id, jpeg1) = seed_song(&env, user.uid, 1, "mp3", None, false, Some(-7.0)).await;
        let (song2_id, jpeg2) = seed_song(&env, user.uid, 2, "mp3", None, false, Some(-9.0)).await;
        let (private_song_id, _) =
            seed_song_with_visibility(&env, user.uid, 99, "mp3", None, true, false, Some(-6.0))
                .await;

        let client = no_redirect_client();
        let base = env.api.base_url().to_string();

        // Allocate room 1 and capture one-time 4-digit PIN.
        let alloc1: Value = client
            .get(format!("{base}/api/vrc/queue/alloc?world=vinyl_lounge"))
            .header("X-Real-IP", "192.0.2.77")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let room = alloc1["room"].as_u64().unwrap() as usize;
        let pin = alloc1["pin"].as_str().unwrap().to_string();
        assert!(room < 128);
        assert_eq!(pin.len(), 4);
        assert!(alloc1["jukebox_url"].as_str().unwrap().contains(&format!("pin={pin}")));

        // Polling state refreshes TTL and NEVER exposes `pin`.
        let state0: Value = client
            .get(format!("{base}/api/vrc/queue/state?world=vinyl_lounge&room={room}"))
            .header("X-Real-IP", "192.0.2.77")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(state0.get("pin").is_none());
        assert_eq!(state0["track_seq"], 0);

        // Wrong PIN with non-existent song_id must STILL return 403 (no song-ID oracle before PIN auth).
        let bad_pin = if pin == "0000" { "9999" } else { "0000" };
        let bad_resp = client
            .post(format!("{base}/api/vrc/queue/enqueue"))
            .header("X-Real-IP", "192.0.2.77")
            .json(&json!({
                "world": "vinyl_lounge",
                "room": room,
                "pin": bad_pin,
                "song_id": 999999,
                "requester_name": "Guest",
                "message": "hi"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::FORBIDDEN);

        // Private songs cannot be enqueued even with a valid PIN.
        let priv_resp = client
            .post(format!("{base}/api/vrc/queue/enqueue"))
            .header("X-Real-IP", "192.0.2.77")
            .json(&json!({
                "world": "vinyl_lounge",
                "room": room,
                "pin": pin,
                "song_id": private_song_id,
                "requester_name": "Yaco",
                "message": "private test"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(priv_resp.status(), StatusCode::NOT_FOUND);

        // Missing `after_seq` on /queue/next must return 400 Bad Request.
        let missing_seq = client
            .get(format!("{base}/api/vrc/queue/next?world=vinyl_lounge&room={room}"))
            .header("X-Real-IP", "192.0.2.77")
            .send()
            .await
            .unwrap();
        assert_eq!(missing_seq.status(), StatusCode::BAD_REQUEST);

        // Valid enqueue strips Unity TMP rich-text brackets & control chars, promotes song 1, and copies R2 cover.
        let enq1: Value = client
            .post(format!("{base}/api/vrc/queue/enqueue"))
            .header("X-Real-IP", "192.0.2.77")
            .json(&json!({
                "world": "vinyl_lounge",
                "room": room,
                "pin": pin,
                "song_id": song1_id,
                "requester_name": "<size=5000>Yaco</size>\n",
                "message": "哈基米驾到"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(enq1["track_seq"], 1);
        assert_eq!(enq1["active_slot"], 1);
        assert!(!enq1["now_playing"]["requester_name"].as_str().unwrap().contains('<'));
        assert!(!enq1["now_playing"]["requester_name"].as_str().unwrap().contains('\n'));
        assert_eq!(
            env.file_host
                .download(&format!("vrc/vinyl_lounge/queue/room-{room}/slot-1.jpg"))
                .await
                .unwrap(),
            jpeg1
        );

        // Queue audio redirects to song 1 and records `vrchat.queue` play.
        let audio1 = client
            .get(format!("{base}/api/vrc/queue/audio?world=vinyl_lounge&room={room}&slot=1"))
            .header("X-Real-IP", "192.0.2.88")
            .send()
            .await
            .unwrap();
        assert_eq!(audio1.status(), StatusCode::FOUND);
        let q_plays = wait_for_play_count(&env.pool, song1_id, 1).await;
        assert_eq!(q_plays.len(), 1);
        assert_eq!(q_plays[0].source_type.as_deref(), Some("vrchat.queue"));
        assert_eq!(
            q_plays[0].source_extra,
            Some(json!({ "world": "vinyl_lounge", "room": room, "slot": 1 }))
        );

        // Enqueue song 2 while song 1 is playing -> lands in queue.
        let enq2: Value = client
            .post(format!("{base}/api/vrc/queue/enqueue"))
            .header("X-Real-IP", "192.0.2.77")
            .json(&json!({
                "world": "vinyl_lounge",
                "room": room,
                "pin": pin,
                "song_id": song2_id,
                "requester_name": "Friend",
                "message": "下一首"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(enq2["track_seq"], 1);
        assert_eq!(enq2["queue"].as_array().unwrap().len(), 1);

        // Advance with after_seq=1 promotes song 2 to seq=2, slot=0 + copies R2 cover.
        let adv1: Value = client
            .get(format!("{base}/api/vrc/queue/next?world=vinyl_lounge&room={room}&after_seq=1"))
            .header("X-Real-IP", "192.0.2.77")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(adv1["track_seq"], 2);
        assert_eq!(adv1["active_slot"], 0);
        assert_eq!(adv1["now_playing"]["track"]["id"], song2_id.0);
        assert_eq!(
            env.file_host
                .download(&format!("vrc/vinyl_lounge/queue/room-{room}/slot-0.jpg"))
                .await
                .unwrap(),
            jpeg2
        );

        // Duplicate advance with stale after_seq=1 is idempotent (must NOT clear song 2).
        let adv_dup: Value = client
            .get(format!("{base}/api/vrc/queue/next?world=vinyl_lounge&room={room}&after_seq=1"))
            .header("X-Real-IP", "192.0.2.77")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(adv_dup["track_seq"], 2);
        assert_eq!(adv_dup["now_playing"]["track"]["id"], song2_id.0);

        // Per-IP room allocation rate limit: 2nd alloc succeeds, 3rd returns 429.
        let alloc2 = client
            .get(format!("{base}/api/vrc/queue/alloc?world=vinyl_lounge"))
            .header("X-Real-IP", "192.0.2.77")
            .send()
            .await
            .unwrap();
        assert_eq!(alloc2.status(), StatusCode::OK);
        let alloc3 = client
            .get(format!("{base}/api/vrc/queue/alloc?world=vinyl_lounge"))
            .header("X-Real-IP", "192.0.2.77")
            .send()
            .await
            .unwrap();
        assert_eq!(alloc3.status(), StatusCode::TOO_MANY_REQUESTS);
    })
    .await;
}

#[tokio::test]
async fn test_vrc_contributors_exposes_usernames_only() {
    with_test_environment_with(TestOptions::default(), |mut env| async move {
        let contrib = with_test_contributor_user(&mut env).await;
        let client = no_redirect_client();
        let base = env.api.base_url().to_string();

        let resp = client
            .get(format!("{base}/api/vrc/contributors?world=vinyl_lounge"))
            .header("X-Real-IP", "198.51.100.9")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CACHE_CONTROL).unwrap(),
            "public, max-age=3600"
        );
        let body: Value = resp.json().await.unwrap();
        let list = body["contributors"].as_array().unwrap();
        assert!(list.iter().any(|c| c["username"] == contrib.name));
        let serialized = body.to_string();
        assert!(!serialized.contains('@'), "Contributor emails must never leak");
    })
    .await;
}

#[tokio::test]
async fn test_vrc_hot_preserves_weekly_order_cover_failure_skips_and_residency_blocks_aba() {
    let opts = TestOptions {
        vrc_cfg: Some(VrcCfg {
            channel_refresh_cooldown_secs: 0,
            channel_bank_min_residency_secs: 300,
            ..VrcCfg::default()
        }),
        ..Default::default()
    };

    with_test_environment_with(opts, |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        // Song A has huge all-time play_count (10000) but only 1 play this week.
        let (song_old_hit, _) = seed_song(&env, user.uid, 1, "mp3", None, false, Some(-7.0)).await;
        // Song B has small all-time play_count (102) but 5 plays this week -> MUST rank #1 on hot!
        let (song_weekly_rising, _) =
            seed_song(&env, user.uid, 2, "mp3", None, false, Some(-8.0)).await;
        // Song C has a missing derived `.webp.jpg` in R2 -> MUST be skipped instead of showing stale art.
        let now = Utc::now();
        let broken_cover_song = Song {
            id: SongId(0),
            display_id: "JM-VRC-BROKEN".to_string(),
            title: "Missing Cover Track".to_string(),
            subtitle: String::new(),
            description: String::new(),
            artist: String::new(),
            file_url: "https://mock-file-host/songs/vrc_broken.mp3".to_string(),
            cover_art_url: "https://mock-file-host/images/cover/does_not_exist.webp".to_string(),
            lyrics: String::new(),
            duration_seconds: 180,
            uploader_uid: user.uid,
            creation_type: 1,
            play_count: 5000,
            like_count: 100,
            is_private: false,
            is_hidden: false,
            release_time: now,
            create_time: now,
            update_time: now,
            explicit: None,
            gain: Some(-6.0),
        };
        let broken_id = SongDao::insert(&env.pool, &broken_cover_song).await.unwrap();

        let mut plays = Vec::new();
        for _ in 0..5 {
            plays.push(SongPlay {
                id: 0,
                song_id: song_weekly_rising,
                user_id: None,
                anonymous_uid: None,
                create_time: now,
                source_type: Some("app.home.hot_weekly".to_string()),
                source_extra: None,
            });
        }
        for _ in 0..2 {
            plays.push(SongPlay {
                id: 0,
                song_id: broken_id,
                user_id: None,
                anonymous_uid: None,
                create_time: now,
                source_type: Some("app.home.hot_weekly".to_string()),
                source_extra: None,
            });
        }
        plays.push(SongPlay {
            id: 0,
            song_id: song_old_hit,
            user_id: None,
            anonymous_uid: None,
            create_time: now,
            source_type: Some("app.home.hot_weekly".to_string()),
            source_extra: None,
        });
        SongDao::insert_plays(&env.pool, &plays).await.unwrap();

        let client = no_redirect_client();
        let base = env.api.base_url().to_string();

        let list: Value = client
            .get(format!("{base}/api/vrc/channel/list?world=vinyl_lounge&channel=hot"))
            .header("X-Real-IP", "203.0.113.50")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let items = list["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "Broken-cover song must be skipped");
        assert_eq!(
            items[0]["id"].as_i64().unwrap(),
            song_weekly_rising.0,
            "Weekly rising song must rank #1 over older hit"
        );
        assert_eq!(items[1]["id"].as_i64().unwrap(), song_old_hit.0);

        // Rotate across banks b, c, d (3 refreshes succeed), then 4th refresh attempts to wrap back
        // onto bank `a` which is protected by `channel_bank_min_residency_secs=300` -> must refuse!
        for expected_buf in ["b", "c", "d"] {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let r: Value = client
                .get(format!("{base}/api/vrc/channel/refresh?world=vinyl_lounge&channel=hot"))
                .header("X-Real-IP", "203.0.113.50")
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(r["buffer"], expected_buf);
            assert_eq!(r["refreshed"], true);
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        let blocked_wrap: Value = client
            .get(format!("{base}/api/vrc/channel/refresh?world=vinyl_lounge&channel=hot"))
            .header("X-Real-IP", "203.0.113.50")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(blocked_wrap["buffer"], "d");
        assert_eq!(blocked_wrap["refreshed"], false);
    })
    .await;
}

#[tokio::test]
async fn test_vrc_queue_pin_lockout_advance_cooldown_and_slot_cleanup() {
    let opts = TestOptions {
        vrc_cfg: Some(VrcCfg {
            queue_advance_cooldown_secs: 30,
            ..VrcCfg::default()
        }),
        ..Default::default()
    };

    with_test_environment_with(opts, |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let (song1_id, _) = seed_song(&env, user.uid, 1, "mp3", None, false, Some(-7.0)).await;
        let client = no_redirect_client();
        let base = env.api.base_url().to_string();

        let alloc: Value = client
            .get(format!("{base}/api/vrc/queue/alloc?world=vinyl_lounge"))
            .header("X-Real-IP", "192.0.2.90")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let room = alloc["room"].as_u64().unwrap() as usize;
        let pin = alloc["pin"].as_str().unwrap().to_string();
        let bad_pin = if pin == "0000" { "9999" } else { "0000" };

        // Invalid API version in enqueue body is rejected with 400.
        assert_eq!(
            client
                .post(format!("{base}/api/vrc/queue/enqueue"))
                .header("X-Real-IP", "192.0.2.90")
                .json(&json!({
                    "world": "vinyl_lounge",
                    "v": 9,
                    "room": room,
                    "pin": pin,
                    "song_id": song1_id
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );

        // 10 wrong PINs return 403; 11th returns 429 and locks out even the real PIN from that IP.
        for _ in 0..10 {
            let r = client
                .post(format!("{base}/api/vrc/queue/enqueue"))
                .header("X-Real-IP", "192.0.2.91")
                .json(&json!({
                    "world": "vinyl_lounge",
                    "room": room,
                    "pin": bad_pin,
                    "song_id": song1_id
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN);
        }
        assert_eq!(
            client
                .post(format!("{base}/api/vrc/queue/enqueue"))
                .header("X-Real-IP", "192.0.2.91")
                .json(&json!({
                    "world": "vinyl_lounge",
                    "room": room,
                    "pin": pin,
                    "song_id": song1_id
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );

        // Legitimate IP enqueues song 1, then advances past it -> clears now_playing & deletes slot keys.
        let enq = client
            .post(format!("{base}/api/vrc/queue/enqueue"))
            .header("X-Real-IP", "192.0.2.90")
            .json(&json!({
                "world": "vinyl_lounge",
                "room": room,
                "pin": pin,
                "song_id": song1_id,
                "requester_name": "Yaco",
                "message": "done"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(enq.status(), StatusCode::OK);

        let adv: Value = client
            .get(format!("{base}/api/vrc/queue/next?world=vinyl_lounge&room={room}&after_seq=1"))
            .header("X-Real-IP", "192.0.2.90")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(adv["track_seq"], 2);
        assert!(adv["now_playing"].is_null());

        // Finished slot key was deleted so audio endpoint no longer redirects to stale track.
        assert_eq!(
            client
                .get(format!("{base}/api/vrc/queue/audio?world=vinyl_lounge&room={room}&slot=1"))
                .header("X-Real-IP", "192.0.2.90")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );

        // Re-enqueue and immediately try to advance within 30s cooldown -> 429 advance_cooldown.
        let enq2: Value = client
            .post(format!("{base}/api/vrc/queue/enqueue"))
            .header("X-Real-IP", "192.0.2.90")
            .json(&json!({
                "world": "vinyl_lounge",
                "room": room,
                "pin": pin,
                "song_id": song1_id
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let seq2 = enq2["track_seq"].as_u64().unwrap();
        assert_eq!(
            client
                .get(format!("{base}/api/vrc/queue/next?world=vinyl_lounge&room={room}&after_seq={seq2}"))
                .header("X-Real-IP", "192.0.2.90")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    })
    .await;
}

async fn get_channel_list(client: &reqwest::Client, base: &str, channel: &str) -> Value {
    client
        .get(format!("{base}/api/vrc/channel/list?world=vinyl_lounge&channel={channel}"))
        .header("X-Real-IP", "203.0.113.70")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Makes the stored list look `age_secs` old and forgets that a refresh was tried recently.
async fn age_channel(env: &mut TestEnvironment, channel: &str, age_secs: i64) {
    let meta_key = format!("vrc:vinyl_lounge:ch:{channel}:meta");
    let raw: String = env.redis.get(&meta_key).await.unwrap();
    let mut meta: Value = serde_json::from_str(&raw).unwrap();
    meta["last_refresh_epoch"] = json!(Utc::now().timestamp() - age_secs);
    let _: () = env.redis.set(&meta_key, meta.to_string()).await.unwrap();
    let _: () = env
        .redis
        .del(format!("vrc:vinyl_lounge:ch:{channel}:auto_refresh"))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_vrc_channel_list_refreshes_itself_when_old() {
    let opts = TestOptions {
        vrc_cfg: Some(VrcCfg {
            channel_refresh_cooldown_secs: 0,
            channel_bank_min_residency_secs: 0,
            channel_auto_refresh_secs: 600,
            ..VrcCfg::default()
        }),
        ..Default::default()
    };

    with_test_environment_with(opts, |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        seed_song(&env, user.uid, 1, "mp3", None, false, None).await;
        let client = no_redirect_client();
        let base = env.api.base_url().to_string();

        for channel in ["recent", "recommend"] {
            let first = get_channel_list(&client, &base, channel).await;
            assert_eq!(first["buffer"], "a", "{channel}");
            assert_eq!(first["items"].as_array().unwrap().len(), 1, "{channel}");
        }
        let (new_song, jpeg) = seed_song(&env, user.uid, 2, "mp3", None, false, None).await;

        // Still young: the stored list is served as it is.
        age_channel(&mut env, "recent", 500).await;
        let young = get_channel_list(&client, &base, "recent").await;
        assert_eq!(young["buffer"], "a");
        assert_eq!(young["items"].as_array().unwrap().len(), 1);

        // Old, and there is a new song: rotates into the next bank with its cover.
        tokio::time::sleep(Duration::from_millis(80)).await; // RedLock releases asynchronously
        age_channel(&mut env, "recent", 601).await;
        let fresh = get_channel_list(&client, &base, "recent").await;
        assert_eq!(fresh["buffer"], "b");
        assert_eq!(fresh["list_rev"], 2);
        assert_eq!(fresh["refreshed"], true);
        assert_eq!(fresh["items"].as_array().unwrap().len(), 2);
        let slot = fresh["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"].as_i64() == Some(new_song.0))
            .expect("the new song is on the wall")["slot"]
            .as_u64()
            .unwrap();
        let copied = env
            .file_host
            .download(&format!("vrc/vinyl_lounge/channel/recent/slot-{slot}.jpg"))
            .await
            .expect("its cover has been copied");
        assert_eq!(copied, jpeg);

        // Old again, but nothing new: same bank and revision, and the list counts as fresh again.
        tokio::time::sleep(Duration::from_millis(80)).await;
        age_channel(&mut env, "recent", 601).await;
        let same = get_channel_list(&client, &base, "recent").await;
        assert_eq!(same["buffer"], "b");
        assert_eq!(same["list_rev"], 2);
        assert_eq!(same["refreshed"], false);
        assert_eq!(same["updated_at"], fresh["updated_at"]);
        assert_eq!(same["items"], fresh["items"]);
        let raw: String = env.redis.get("vrc:vinyl_lounge:ch:recent:meta").await.unwrap();
        let meta: Value = serde_json::from_str(&raw).unwrap();
        assert!(Utc::now().timestamp() - meta["last_refresh_epoch"].as_i64().unwrap() < 60);

        // A random selection is never replaced unasked.
        age_channel(&mut env, "recommend", 6000).await;
        let random = get_channel_list(&client, &base, "recommend").await;
        assert_eq!(random["buffer"], "a");
        assert_eq!(random["items"].as_array().unwrap().len(), 1);
    })
    .await;
}
