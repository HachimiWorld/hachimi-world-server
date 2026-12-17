mod common;

use crate::common::{auth, publish, CommonParse, TestEnvironment};
use chrono::{TimeDelta, Utc};
use common::with_test_environment;
use hachimi_world_server::db::song::{ISongDao, SongDao, SongId, SongLike, SongPlay};
use hachimi_world_server::db::user::UserId;
use hachimi_world_server::service::creator_recommend::strategy::RecommendReason;
use hachimi_world_server::web::routes::recommend::{RecommendCreatorsReq, RecommendCreatorsResp};
use hachimi_world_server::web::routes::user::{FollowReq, FollowResp};
use redis::AsyncTypedCommands;

async fn add_plays(env: &TestEnvironment, song_id: SongId, count: usize) {
    let now = Utc::now();
    let plays: Vec<SongPlay> = (0..count)
        .map(|i| SongPlay {
            id: 0,
            song_id,
            user_id: None,
            anonymous_uid: Some(i as i64 + 1),
            create_time: now,
            source_type: None,
            source_extra: None,
        })
        .collect();
    SongDao::insert_plays(&env.pool, &plays).await.unwrap();
}

async fn add_like(env: &TestEnvironment, song_id: SongId, user_id: UserId) {
    SongDao::insert_likes(
        &env.pool,
        &[SongLike {
            song_id,
            user_id,
            playback_position_secs: None,
            create_time: Utc::now(),
        }],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_recommend_creators_admits_single_song_and_populates_follow_state() {
    with_test_environment(|mut env| async move {
        let contributor = auth::with_test_contributor_user(&mut env).await;
        let viewer = auth::with_new_random_test_user(&mut env).await;
        let creator_a = auth::with_new_random_test_user(&mut env).await;
        let creator_b = auth::with_new_random_test_user(&mut env).await;
        let _listener_without_songs = auth::with_new_random_test_user(&mut env).await;

        // Viewer also publishes a song to confirm self-exclusion when signed in
        publish::create_approved_song(
            &mut env,
            &viewer.token.access_token,
            &contributor.token.access_token,
            "Viewer Song",
        )
        .await;

        // Creator A has only 1 recent song (single-song admission + newcomer badge)
        let song_a = publish::create_approved_song(
            &mut env,
            &creator_a.token.access_token,
            &contributor.token.access_token,
            "Single Hit",
        )
        .await;
        add_plays(&env, song_a.id, 15).await;

        // Creator B has 4 older songs: #1 highest engagement, #4 newest
        let mut b_songs = Vec::new();
        for idx in 1..=4 {
            let s = publish::create_approved_song(
                &mut env,
                &creator_b.token.access_token,
                &contributor.token.access_token,
                &format!("Track {idx}"),
            )
            .await;
            let rel = Utc::now() - TimeDelta::days((5 - idx) as i64 * 15);
            sqlx::query("UPDATE songs SET release_time = $1, create_time = $1 WHERE id = $2")
                .bind(rel)
                .bind(s.id.0)
                .execute(&env.pool)
                .await
                .unwrap();
            b_songs.push(s);
        }
        add_plays(&env, b_songs[0].id, 50).await;
        add_like(&env, b_songs[0].id, viewer.uid).await;
        add_plays(&env, b_songs[1].id, 20).await;
        add_plays(&env, b_songs[2].id, 10).await;

        // Viewer follows Creator A
        env.api.set_token(viewer.token.access_token.clone());
        env.api
            .post("/user/follow", &FollowReq { target_uid: creator_a.uid })
            .await
            .parse_resp::<FollowResp>()
            .await
            .unwrap();

        // Anonymous request: sees viewer, creator_a, creator_b; is_following is None
        env.api.clear_token();
        let anon_resp: RecommendCreatorsResp = env
            .api
            .get_query(
                "/recommend/creators",
                &RecommendCreatorsReq {
                    limit: Some(10),
                    seed: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(anon_resp.items.len(), 3);
        assert!(anon_resp.items.iter().all(|i| i.user.is_following.is_none()));

        // Signed-in request as viewer: self excluded, follow state populated
        env.api.set_token(viewer.token.access_token.clone());
        let auth_resp: RecommendCreatorsResp = env
            .api
            .get_query(
                "/recommend/creators",
                &RecommendCreatorsReq {
                    limit: Some(10),
                    seed: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        assert_eq!(auth_resp.items.len(), 2);
        assert!(auth_resp.items.iter().all(|i| i.user.uid != viewer.uid));

        let item_a = auth_resp
            .items
            .iter()
            .find(|i| i.user.uid == creator_a.uid)
            .expect("single-song creator should be included");
        assert_eq!(item_a.public_song_count, 1);
        assert_eq!(item_a.user.is_following, Some(true));
        assert_eq!(item_a.reason, Some(RecommendReason::Newcomer));
        assert_eq!(item_a.songs.len(), 1);
        assert!(item_a.songs[0].lyrics.is_empty());
        assert!(item_a.songs[0].audio_url.is_empty());

        let item_b = auth_resp
            .items
            .iter()
            .find(|i| i.user.uid == creator_b.uid)
            .expect("multi-song creator should be included");
        assert_eq!(item_b.public_song_count, 4);
        assert_eq!(item_b.user.is_following, Some(false));
        assert_eq!(item_b.reason, None);
        assert_eq!(item_b.songs.len(), 3);
        assert_eq!(item_b.songs[0].id, b_songs[0].id);
        assert_eq!(item_b.songs[1].id, b_songs[3].id);
        assert_eq!(item_b.songs[2].id, b_songs[1].id);
    })
    .await;
}

#[tokio::test]
async fn test_recommend_creators_realtime_filtering_and_validation() {
    with_test_environment(|mut env| async move {
        let contributor = auth::with_test_contributor_user(&mut env).await;

        let mut creators = Vec::new();
        let mut first_creator_songs = Vec::new();
        for c_idx in 0..5 {
            let user = auth::with_new_random_test_user(&mut env).await;
            let song_count = if c_idx == 0 { 4 } else { 1 };
            for s_idx in 0..song_count {
                let s = publish::create_approved_song(
                    &mut env,
                    &user.token.access_token,
                    &contributor.token.access_token,
                    &format!("C{c_idx}-S{s_idx}"),
                )
                .await;
                if c_idx == 0 {
                    first_creator_songs.push(s);
                }
            }
            creators.push(user);
        }

        // Warm L1 snapshot cache and verify deterministic seed output
        env.api.clear_token();
        let first_run: RecommendCreatorsResp = env
            .api
            .get_query(
                "/recommend/creators",
                &RecommendCreatorsReq {
                    limit: Some(5),
                    seed: Some("seed-a".to_string()),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let second_run: RecommendCreatorsResp = env
            .api
            .get_query(
                "/recommend/creators",
                &RecommendCreatorsReq {
                    limit: Some(5),
                    seed: Some("seed-a".to_string()),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(first_run.items.len(), 5);
        assert_eq!(
            first_run.items.iter().map(|i| i.user.uid).collect::<Vec<_>>(),
            second_run.items.iter().map(|i| i.user.uid).collect::<Vec<_>>()
        );

        // Hide the top song of creators[0] AND ban creators[1] WITHOUT clearing L1 snapshot cache.
        let hidden_song_id = first_creator_songs[0].id;
        SongDao::set_hidden(&env.pool, hidden_song_id, true)
            .await
            .unwrap();
        let _ = env
            .redis
            .del(format!("song:detail:{}", hidden_song_id))
            .await
            .unwrap();

        sqlx::query("UPDATE users SET is_banned = true WHERE id = $1")
            .bind(creators[1].uid.0)
            .execute(&env.pool)
            .await
            .unwrap();
        let _ = env
            .redis
            .del(format!("user_profile:uid={}", creators[1].uid))
            .await
            .unwrap();

        let after_resp: RecommendCreatorsResp = env
            .api
            .get_query(
                "/recommend/creators",
                &RecommendCreatorsReq {
                    limit: Some(10),
                    seed: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        assert_eq!(after_resp.items.len(), 4);
        assert!(after_resp.items.iter().all(|i| i.user.uid != creators[1].uid));
        let c0 = after_resp
            .items
            .iter()
            .find(|i| i.user.uid == creators[0].uid)
            .expect("creator 0 should still appear with backfilled songs");
        assert_eq!(c0.public_song_count, 3);
        assert_eq!(c0.songs.len(), 3);
        assert!(c0.songs.iter().all(|s| s.id != hidden_song_id));

        // Invalid limit & invalid seed validation
        let bad_limit_err = env
            .api
            .get_query(
                "/recommend/creators",
                &RecommendCreatorsReq {
                    limit: Some(100),
                    seed: None,
                },
            )
            .await
            .parse_resp::<RecommendCreatorsResp>()
            .await
            .unwrap_err();
        assert_eq!(bad_limit_err.code, "invalid_limit");

        let bad_seed_err = env
            .api
            .get_query(
                "/recommend/creators",
                &RecommendCreatorsReq {
                    limit: Some(5),
                    seed: Some("x".repeat(65)),
                },
            )
            .await
            .parse_resp::<RecommendCreatorsResp>()
            .await
            .unwrap_err();
        assert_eq!(bad_seed_err.code, "invalid_seed");
    })
    .await;
}
