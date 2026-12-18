use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::publish_template;
use crate::common::{with_test_environment, CommonParse};
use chrono::Utc;
use hachimi_world_server::db::creator::CreatorDao;
use hachimi_world_server::db::song::{ISongDao, SongDao, SongId, SongPlay};
use hachimi_world_server::service;
use hachimi_world_server::web::routes::publish::review::{ApproveReviewReq, RejectReviewReq};
use hachimi_world_server::web::routes::publish::PublishResp;
use std::time::Duration;

mod common;

async fn publish_and_approve(
    env: &mut common::TestEnvironment,
    user_token: &str,
    contributor_token: &str,
    jmid: Option<&str>,
) -> SongId {
    env.api.set_token(user_token.to_string());
    let mut req = publish_template(env).await;
    req.jmid = jmid.map(ToString::to_string);
    let resp: PublishResp = env
        .api
        .post("/publish/publish", &req)
        .await
        .parse_resp()
        .await
        .unwrap();

    env.api.set_token(contributor_token.to_string());
    env.api
        .post(
            "/publish/review/approve",
            &ApproveReviewReq {
                review_id: resp.review_id,
                comment: None,
            },
        )
        .await
        .parse_resp::<()>()
        .await
        .unwrap();

    SongDao::get_by_display_id(&env.pool, &resp.song_display_id)
        .await
        .unwrap()
        .expect("approved song must exist")
        .id
}

#[tokio::test]
async fn test_materialize_on_approve_and_recompute_on_hide_restore() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        assert!(CreatorDao::get_by_user_id(&env.pool, user.uid).await.unwrap().is_none());

        // 1. Approve first random-JMID song => creator materialized with public_song_count = 1.
        let song1 = publish_and_approve(
            &mut env,
            &user.token.access_token,
            &contributor.token.access_token,
            None,
        )
        .await;

        let c1 = CreatorDao::get_by_user_id(&env.pool, user.uid)
            .await
            .unwrap()
            .expect("creator row should be materialized");
        assert_eq!(c1.jmid_prefix, None);
        assert!(!c1.jmid_prefix_active);
        assert_eq!(c1.public_song_count, 1);
        assert!(c1.first_release_time.is_some());
        assert_eq!(c1.first_release_time, c1.latest_release_time);
        assert!(c1.is_public_creator());

        let active_list = CreatorDao::list_active_public_creators(&env.pool).await.unwrap();
        assert_eq!(active_list.len(), 1);
        assert_eq!(active_list[0].user_id, user.uid);

        // 2. Approve second random-JMID song => public_song_count = 2.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let song2 = publish_and_approve(
            &mut env,
            &user.token.access_token,
            &contributor.token.access_token,
            None,
        )
        .await;

        let c2 = CreatorDao::get_by_user_id(&env.pool, user.uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(c2.public_song_count, 2);
        assert!(c2.first_release_time <= c2.latest_release_time);

        // 3. Hide song1 => public_song_count drops synchronously to 1.
        let mut tx = env.pool.begin().await.unwrap();
        service::song::set_hidden(&mut tx, song1, true).await.unwrap();
        tx.commit().await.unwrap();

        let c_after_hide1 = CreatorDao::get_by_user_id(&env.pool, user.uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(c_after_hide1.public_song_count, 1);
        assert!(c_after_hide1.is_public_creator());

        // 4. Hide song2 => public_song_count drops to 0, no longer listed as active public creator.
        let mut tx = env.pool.begin().await.unwrap();
        service::song::set_hidden(&mut tx, song2, true).await.unwrap();
        tx.commit().await.unwrap();

        let c_after_hide2 = CreatorDao::get_by_user_id(&env.pool, user.uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(c_after_hide2.public_song_count, 0);
        assert_eq!(c_after_hide2.total_play_count, 0);
        assert_eq!(c_after_hide2.first_release_time, None);
        assert_eq!(c_after_hide2.latest_release_time, None);
        assert!(!c_after_hide2.is_public_creator());
        assert!(CreatorDao::list_active_public_creators(&env.pool).await.unwrap().is_empty());

        // 5. Restore song1 => public_song_count returns to 1.
        let mut tx = env.pool.begin().await.unwrap();
        service::song::set_hidden(&mut tx, song1, false).await.unwrap();
        tx.commit().await.unwrap();

        let c_restored = CreatorDao::get_by_user_id(&env.pool, user.uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(c_restored.public_song_count, 1);
        assert!(c_restored.is_public_creator());
    })
    .await
}

#[tokio::test]
async fn test_reject_pending_prefix_preserves_legacy_creator_but_cleans_first_time_applicant() {
    with_test_environment(|mut env| async move {
        let legacy_user = with_new_random_test_user(&mut env).await;
        let fresh_user = with_new_random_test_user(&mut env).await;
        let other_user = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        // Legacy creator already has 1 approved random-JMID song (jmid_prefix = NULL).
        publish_and_approve(
            &mut env,
            &legacy_user.token.access_token,
            &contributor.token.access_token,
            None,
        )
        .await;

        // Legacy creator reserves custom prefix REJT on their existing row.
        tokio::time::sleep(Duration::from_millis(100)).await;
        env.api.set_token(legacy_user.token.access_token.clone());
        let mut req = publish_template(&env).await;
        req.jmid = Some("JM-REJT-001".to_string());
        let legacy_custom_resp: PublishResp = env
            .api
            .post("/publish/publish", &req)
            .await
            .parse_resp()
            .await
            .unwrap();

        let pending = CreatorDao::get_by_user_id(&env.pool, legacy_user.uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pending.jmid_prefix.as_deref(), Some("REJT"));
        assert!(!pending.jmid_prefix_active);
        assert_eq!(pending.public_song_count, 1);

        // Contributor rejects the submission => prefix released to NULL, row & stats preserved!
        env.api.set_token(contributor.token.access_token.clone());
        env.api
            .post(
                "/publish/review/reject",
                &RejectReviewReq {
                    review_id: legacy_custom_resp.review_id,
                    comment: "rejected for test".to_string(),
                },
            )
            .await
            .parse_resp::<()>()
            .await
            .unwrap();

        let after_reject = CreatorDao::get_by_user_id(&env.pool, legacy_user.uid)
            .await
            .unwrap()
            .expect("legacy creator row must be preserved on rejection");
        assert_eq!(after_reject.jmid_prefix, None);
        assert!(!after_reject.jmid_prefix_active);
        assert_eq!(after_reject.public_song_count, 1);

        // Another user can now claim the released REJT prefix.
        env.api.set_token(other_user.token.access_token.clone());
        let mut req_other = publish_template(&env).await;
        req_other.jmid = Some("JM-REJT-001".to_string());
        env.api
            .post("/publish/publish", &req_other)
            .await
            .parse_resp::<PublishResp>()
            .await
            .unwrap();

        // Brand-new applicant with 0 songs who gets rejected has their row cleaned up completely.
        env.api.set_token(fresh_user.token.access_token.clone());
        let mut req_fresh = publish_template(&env).await;
        req_fresh.jmid = Some("JM-NEWB-001".to_string());
        let fresh_resp: PublishResp = env
            .api
            .post("/publish/publish", &req_fresh)
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(contributor.token.access_token.clone());
        env.api
            .post(
                "/publish/review/reject",
                &RejectReviewReq {
                    review_id: fresh_resp.review_id,
                    comment: "reject fresh applicant".to_string(),
                },
            )
            .await
            .parse_resp::<()>()
            .await
            .unwrap();

        assert!(
            CreatorDao::get_by_user_id(&env.pool, fresh_user.uid)
                .await
                .unwrap()
                .is_none(),
            "rejected first-time applicant with 0 public songs should not leave an empty row"
        );
    })
    .await
}

#[tokio::test]
async fn test_hiding_all_songs_preserves_active_jmid_prefix_ownership() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        let song_id = publish_and_approve(
            &mut env,
            &user.token.access_token,
            &contributor.token.access_token,
            Some("JM-KEEP-001"),
        )
        .await;

        let mut tx = env.pool.begin().await.unwrap();
        service::song::set_hidden(&mut tx, song_id, true).await.unwrap();
        tx.commit().await.unwrap();

        let creator = CreatorDao::get_by_user_id(&env.pool, user.uid)
            .await
            .unwrap()
            .expect("creator row must remain to preserve JMID ownership");
        assert_eq!(creator.jmid_prefix.as_deref(), Some("KEEP"));
        assert!(creator.jmid_prefix_active);
        assert_eq!(creator.public_song_count, 0);
        assert!(!creator.is_public_creator());
    })
    .await
}

#[tokio::test]
async fn test_reconcile_refreshes_plays_skips_unchanged_and_heals_drift() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let stale_user = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        let public_song = publish_and_approve(
            &mut env,
            &user.token.access_token,
            &contributor.token.access_token,
            Some("JM-PLAY-001"),
        )
        .await;

        tokio::time::sleep(Duration::from_millis(100)).await;
        let hidden_song = publish_and_approve(
            &mut env,
            &user.token.access_token,
            &contributor.token.access_token,
            Some("JM-PLAY-002"),
        )
        .await;

        let mut tx = env.pool.begin().await.unwrap();
        service::song::set_hidden(&mut tx, hidden_song, true).await.unwrap();
        tx.commit().await.unwrap();

        // Insert 3 plays on the public song and 5 plays on the hidden song.
        let now = Utc::now();
        let mut plays = Vec::new();
        for _ in 0..3 {
            plays.push(SongPlay {
                id: 0,
                song_id: public_song,
                user_id: Some(contributor.uid),
                anonymous_uid: None,
                create_time: now,
                source_type: Some("app.home.recommend".to_string()),
                source_extra: None,
            });
        }
        for _ in 0..5 {
            plays.push(SongPlay {
                id: 0,
                song_id: hidden_song,
                user_id: Some(contributor.uid),
                anonymous_uid: None,
                create_time: now,
                source_type: Some("app.home.recommend".to_string()),
                source_extra: None,
            });
        }
        SongDao::insert_plays(&env.pool, &plays).await.unwrap();

        // 1. Reconcile updates total_play_count to 3 (excluding hidden song plays).
        let report1 = service::creator::reconcile_creators_stats(&env.pool)
            .await
            .unwrap()
            .expect("lock should be acquired");
        assert_eq!(report1.upserted_rows, 1);
        assert_eq!(report1.zeroed_rows, 0);

        let creator = CreatorDao::get_by_user_id(&env.pool, user.uid).await.unwrap().unwrap();
        assert_eq!(creator.public_song_count, 1);
        assert_eq!(creator.total_play_count, 3);
        assert_eq!(creator.jmid_prefix.as_deref(), Some("PLAY"));
        assert!(creator.jmid_prefix_active);

        // 2. Running reconcile again with no changes performs zero writes.
        let report2 = service::creator::reconcile_creators_stats(&env.pool)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report2.upserted_rows, 0);
        assert_eq!(report2.zeroed_rows, 0);

        // 3. Inject artificial drift + a stale creator row with 0 songs and verify self-healing.
        sqlx::query("UPDATE creators SET public_song_count = 99, total_play_count = 999 WHERE user_id = $1")
            .bind(user.uid)
            .execute(&env.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO creators (user_id, jmid_prefix, active, create_time, update_time, public_song_count, total_play_count)
             VALUES ($1, NULL, false, NOW(), NOW(), 5, 100)",
        )
        .bind(stale_user.uid)
        .execute(&env.pool)
        .await
        .unwrap();

        let report3 = service::creator::reconcile_creators_stats(&env.pool)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report3.upserted_rows, 1);
        assert_eq!(report3.zeroed_rows, 1);

        let healed = CreatorDao::get_by_user_id(&env.pool, user.uid).await.unwrap().unwrap();
        assert_eq!(healed.public_song_count, 1);
        assert_eq!(healed.total_play_count, 3);

        let zeroed = CreatorDao::get_by_user_id(&env.pool, stale_user.uid).await.unwrap().unwrap();
        assert_eq!(zeroed.public_song_count, 0);
        assert_eq!(zeroed.total_play_count, 0);

        // 4. Verify batch lookup returns both rows cleanly.
        let batch = CreatorDao::list_by_user_ids(&env.pool, &[user.uid, stale_user.uid])
            .await
            .unwrap();
        assert_eq!(batch.len(), 2);
    })
    .await
}
