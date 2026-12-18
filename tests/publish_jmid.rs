use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::publish_template;
use crate::common::with_test_environment;
use crate::common::CommonParse;
use hachimi_world_server::db::creator::CreatorDao;
use hachimi_world_server::db::song::{ISongDao, SongDao};
use hachimi_world_server::web::routes::publish::jmid::{
    JmidCheckPReq, JmidCheckPResp, JmidCheckReq, JmidGetNextResp, JmidMineResp,
};
use hachimi_world_server::web::routes::publish::review::{ApproveReviewReq, RejectReviewReq};
use hachimi_world_server::web::routes::publish::{ChangeJmidReq, PublishResp};
use std::time::Duration;

mod common;

#[tokio::test]
async fn test_check_jmid_prefix_should_not_available_when_used() {
    with_test_environment(|mut env| async move {
        let _user = with_new_random_test_user(&mut env).await;

        // Never used prefix should be available
        let resp = env.api.get_query("/publish/jmid/check_prefix", &JmidCheckPReq {
            jmid_prefix: "ABCD".to_string(),
        }).await.parse_resp::<JmidCheckPResp>().await.unwrap();
        assert_eq!(resp.result, true);

        // Publish with this prefix
        let mut req = publish_template(&env).await;
        req.jmid = Some("JM-ABCD-001".to_string());

        let _resp = env.api.post("/publish/publish", &req)
            .await
            .parse_resp::<PublishResp>()
            .await
            .unwrap();

        let resp = env.api.get_query("/publish/jmid/check_prefix", &JmidCheckPReq {
            jmid_prefix: "ABCD".to_string(),
        }).await.parse_resp::<JmidCheckPResp>().await.unwrap();
        assert_eq!(resp.result, false);
    }).await
}

#[tokio::test]
async fn test_check_jmid() {
    with_test_environment(|mut env| async move {
        let _user = with_new_random_test_user(&mut env).await;
        let resp = env.api.get_query("/publish/jmid/check", &JmidCheckReq {
            jmid: "JM-TEST-001".to_string(),
        }).await.parse_resp::<JmidCheckPResp>().await.unwrap();
        assert_eq!(resp.result, true);

        // Publish with this prefix
        let mut req = publish_template(&env).await;
        req.jmid = Some("JM-TEST-001".to_string());

        let _resp = env.api.post("/publish/publish", &req)
            .await.parse_resp::<PublishResp>().await.unwrap();

        // Check the same jmid should not be available
        let resp = env.api.get_query("/publish/jmid/check", &JmidCheckReq {
            jmid: "JM-TEST-001".to_string(),
        }).await.parse_resp::<JmidCheckPResp>().await.unwrap();
        assert_eq!(resp.result, false);

        // Check another jmid with same prefix should be available
        let resp = env.api.get_query("/publish/jmid/check", &JmidCheckReq {
            jmid: "JM-TEST-002".to_string(),
        }).await.parse_resp::<JmidCheckPResp>().await.unwrap();
        assert_eq!(resp.result, true);
    }).await
}

#[tokio::test]
async fn test_next_jmid() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;

        // Publish with a jmid
        let mut req = publish_template(&env).await;
        req.jmid = Some("JM-TEST-001".to_string());

        let publish_resp = env.api.post("/publish/publish", &req)
            .await.parse_resp::<PublishResp>().await.unwrap();

        // Approve this
        let _cont = with_test_contributor_user(&mut env).await;
        let _resp = env.api.post("/publish/review/approve", &ApproveReviewReq {
            review_id: publish_resp.review_id,
            comment: None,
        }).await.parse_resp::<()>().await.unwrap();

        // Check the next jmid should be JM-TEST-002
        env.api.set_token(user.token.access_token.clone());
        let resp = env.api.get("/publish/jmid/get_next").await.parse_resp::<JmidGetNextResp>().await.unwrap();
        assert_eq!(resp.jmid, "TEST-002");
    }).await
}

#[tokio::test]
async fn test_null_jmid_prefix_creator_can_read_reserve_and_activate() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;

        // 1. Legacy uploader publishes a song without custom JMID (random JM-XXXX-nnn).
        let mut legacy_req = publish_template(&env).await;
        legacy_req.jmid = None;
        let legacy_publish: PublishResp = env.api.post("/publish/publish", &legacy_req)
            .await
            .parse_resp()
            .await
            .unwrap();

        let contributor = with_test_contributor_user(&mut env).await;
        env.api.post("/publish/review/approve", &ApproveReviewReq {
            review_id: legacy_publish.review_id,
            comment: None,
        }).await.parse_resp::<()>().await.unwrap();

        let legacy_song = SongDao::get_by_display_id(&env.pool, &legacy_publish.song_display_id)
            .await
            .unwrap()
            .expect("approved legacy song should exist");

        // 2. Approving the legacy random-JMID song automatically materialized a `creators` row
        //    with `jmid_prefix = NULL`, `active = false`, and `public_song_count = 1`.
        let materialized = CreatorDao::get_by_user_id(&env.pool, user.uid)
            .await
            .unwrap()
            .expect("approving legacy random-JMID song should materialize creators row");
        assert_eq!(materialized.jmid_prefix, None);
        assert!(!materialized.jmid_prefix_active);
        assert_eq!(materialized.public_song_count, 1);
        assert!(materialized.is_public_creator());

        // 3. All read/change endpoints must treat jmid_prefix = NULL as "not specified yet".
        env.api.set_token(user.token.access_token.clone());
        let mine: JmidMineResp = env.api.get("/publish/jmid/mine")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(mine.jmid_prefix, None);

        let next_err = env.api.get("/publish/jmid/get_next")
            .await
            .parse_resp::<JmidGetNextResp>()
            .await
            .unwrap_err();
        assert_eq!(next_err.code, "jmid_prefix_not_specified");

        let change_err = env.api.post("/publish/change_jmid", &ChangeJmidReq {
            song_id: legacy_song.id,
            old_jmid: legacy_song.display_id.clone(),
            new_jmid: "JM-LGXY-001".to_string(),
        }).await.parse_resp::<()>().await.unwrap_err();
        assert_eq!(change_err.code, "jmid_prefix_not_specified");

        // 4. Publishing with a new custom prefix must reserve it IN PLACE on the existing row.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut custom_req = publish_template(&env).await;
        custom_req.jmid = Some("JM-LGXY-001".to_string());
        let custom_publish: PublishResp = env.api.post("/publish/publish", &custom_req)
            .await
            .parse_resp()
            .await
            .unwrap();

        let creator_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM creators WHERE user_id = $1")
            .bind(user.uid)
            .fetch_one(&env.pool)
            .await
            .unwrap();
        assert_eq!(creator_count, 1, "must update existing creator row instead of inserting duplicate");

        let creator = CreatorDao::get_by_user_id(&env.pool, user.uid)
            .await
            .unwrap()
            .expect("creator row should exist");
        assert_eq!(creator.jmid_prefix.as_deref(), Some("LGXY"));
        assert!(!creator.jmid_prefix_active);
        assert_eq!(creator.public_song_count, 1);

        let mine_pending: JmidMineResp = env.api.get("/publish/jmid/mine")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(mine_pending.jmid_prefix.as_deref(), Some("LGXY"));

        let next_pending_err = env.api.get("/publish/jmid/get_next")
            .await
            .parse_resp::<JmidGetNextResp>()
            .await
            .unwrap_err();
        assert_eq!(next_pending_err.code, "jmid_prefix_inactive");

        // Submitting a second song before first custom-prefix approval must be rejected as pending.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut second_req = publish_template(&env).await;
        second_req.jmid = Some("JM-LGXY-002".to_string());
        let pending_err = env.api.post("/publish/publish", &second_req)
            .await
            .parse_resp::<PublishResp>()
            .await
            .unwrap_err();
        assert_eq!(pending_err.code, "pending");

        // 5. Approving the review activates the reserved prefix on that same row.
        env.api.set_token(contributor.token.access_token.clone());
        env.api.post("/publish/review/approve", &ApproveReviewReq {
            review_id: custom_publish.review_id,
            comment: None,
        }).await.parse_resp::<()>().await.unwrap();

        let activated = CreatorDao::get_by_user_id(&env.pool, user.uid)
            .await
            .unwrap()
            .expect("creator row should exist");
        assert_eq!(activated.jmid_prefix.as_deref(), Some("LGXY"));
        assert!(activated.jmid_prefix_active);
        assert_eq!(activated.active_jmid_prefix(), Some("LGXY"));
        assert_eq!(activated.public_song_count, 2);

        // 6. get_next (2 published songs => starts at 003) and change_jmid now work with the activated prefix.
        env.api.set_token(user.token.access_token.clone());
        let next_resp: JmidGetNextResp = env.api.get("/publish/jmid/get_next")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(next_resp.jmid, "LGXY-003");

        env.api.post("/publish/change_jmid", &ChangeJmidReq {
            song_id: legacy_song.id,
            old_jmid: legacy_song.display_id,
            new_jmid: "JM-LGXY-002".to_string(),
        }).await.parse_resp::<()>().await.unwrap();
    }).await
}

#[tokio::test]
async fn test_null_jmid_prefix_row_untouched_when_random_jmid_submission_rejected() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;

        sqlx::query(
            "INSERT INTO creators (user_id, jmid_prefix, active, create_time, update_time, public_song_count)
             VALUES ($1, NULL, false, NOW(), NOW(), 1)",
        )
        .bind(user.uid)
        .execute(&env.pool)
        .await
        .unwrap();

        // Submit with random JMID (jmid = None) and reject it.
        let mut req = publish_template(&env).await;
        req.jmid = None;
        let publish_resp: PublishResp = env.api.post("/publish/publish", &req)
            .await
            .parse_resp()
            .await
            .unwrap();

        let _contributor = with_test_contributor_user(&mut env).await;
        env.api.post("/publish/review/reject", &RejectReviewReq {
            review_id: publish_resp.review_id,
            comment: "reject random jmid".to_string(),
        }).await.parse_resp::<()>().await.unwrap();

        // Existing NULL-prefix creator row must remain intact.
        let creator = CreatorDao::get_by_user_id(&env.pool, user.uid)
            .await
            .unwrap()
            .expect("NULL-prefix creator row must not be deleted on random-JMID rejection");
        assert_eq!(creator.jmid_prefix, None);
        assert!(!creator.jmid_prefix_active);
        assert_eq!(creator.public_song_count, 1);
    }).await
}