mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::publish_template;
use crate::common::{with_test_environment, CommonParse, TestEnvironment};
use hachimi_world_server::db::song::{ISongDao, SongDao, SongId};
use hachimi_world_server::db::user::{UserDao, UserId};
use hachimi_world_server::db::CrudDao;
use hachimi_world_server::service;
use hachimi_world_server::service::mention::MentionInput;
use hachimi_world_server::service::user::PublicUserProfile;
use hachimi_world_server::web::routes::comment::{
    CreateReq as CommentCreateReq, CreateResp as CommentCreateResp, ListReq as CommentListReq,
    ListResp as CommentListResp,
};
use hachimi_world_server::web::routes::message::{
    ReceivedLikesReq, ReceivedLikesResp, ReceivedMentionsReq, ReceivedMentionsResp,
};
use hachimi_world_server::web::routes::moment::{
    CreateReq as MomentCreateReq, CreateResp as MomentCreateResp, ListByUserReq, ListResp as MomentListResp,
};
use hachimi_world_server::web::routes::publish::review::ApproveReviewReq;
use hachimi_world_server::web::routes::publish::PublishResp;
use hachimi_world_server::web::routes::song::LikeReq;
use hachimi_world_server::web::routes::user::{
    FollowReq, FollowingListReq, FollowingListResp, GetProfileReq,
};

async fn submit_song(env: &mut TestEnvironment, user_token: &str) -> PublishResp {
    env.api.set_token(user_token.to_string());
    let mut req = publish_template(env).await;
    req.jmid = None;
    env.api.post("/publish/publish", &req).await.parse_resp().await.unwrap()
}

async fn approve_song(
    env: &mut TestEnvironment,
    contributor_token: &str,
    submitted: &PublishResp,
) -> SongId {
    env.api.set_token(contributor_token.to_string());
    env.api
        .post(
            "/publish/review/approve",
            &ApproveReviewReq {
                review_id: submitted.review_id,
                comment: None,
            },
        )
        .await
        .parse_resp::<()>()
        .await
        .unwrap();

    SongDao::get_by_display_id(&env.pool, &submitted.song_display_id)
        .await
        .unwrap()
        .expect("approved song should exist")
        .id
}

async fn get_profile(env: &TestEnvironment, uid: UserId) -> PublicUserProfile {
    env.api
        .get_query("/user/profile", &GetProfileReq { uid })
        .await
        .parse_resp()
        .await
        .unwrap()
}

async fn ban_user(env: &TestEnvironment, uid: UserId) {
    let mut user = UserDao::get_by_id(&env.pool, uid).await.unwrap().unwrap();
    user.is_banned = true;
    UserDao::update_by_id(&env.pool, &user).await.unwrap();
    service::user::refresh_after_profile_change(&env.app_state, &user).await;
}

#[tokio::test]
async fn test_public_profile_is_creator_lifecycle() {
    with_test_environment(|mut env| async move {
        let author = with_new_random_test_user(&mut env).await;
        let non_creator = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        // 1. Prime the 50-minute Redis base profile cache BEFORE author becomes a creator.
        assert!(!get_profile(&env, author.uid).await.is_creator);
        assert!(!get_profile(&env, non_creator.uid).await.is_creator);

        // 2. Pending upload must NOT mark the uploader as a creator yet.
        let submitted = submit_song(&mut env, &author.token.access_token).await;
        assert!(!get_profile(&env, author.uid).await.is_creator);

        // 3. Approval immediately flips is_creator to true even with warm Redis cache;
        //    non_creator remains false.
        let song_id = approve_song(&mut env, &contributor.token.access_token, &submitted).await;
        assert!(get_profile(&env, author.uid).await.is_creator);
        assert!(!get_profile(&env, non_creator.uid).await.is_creator);

        // 4. Hiding the only song revokes is_creator; restoring brings it back.
        let mut tx = env.pool.begin().await.unwrap();
        service::song::set_hidden(&mut tx, song_id, true).await.unwrap();
        tx.commit().await.unwrap();
        assert!(!get_profile(&env, author.uid).await.is_creator);

        let mut tx = env.pool.begin().await.unwrap();
        service::song::set_hidden(&mut tx, song_id, false).await.unwrap();
        tx.commit().await.unwrap();
        assert!(get_profile(&env, author.uid).await.is_creator);

        // 5. Banning suppresses is_creator even while public_song_count > 0.
        ban_user(&env, author.uid).await;
        let banned_profile = get_profile(&env, author.uid).await;
        assert!(banned_profile.is_banned);
        assert!(!banned_profile.is_creator);
    })
    .await
}

#[tokio::test]
async fn test_is_creator_across_social_feeds_and_ban() {
    with_test_environment(|mut env| async move {
        let creator = with_new_random_test_user(&mut env).await;
        let listener = with_new_random_test_user(&mut env).await;
        let target_creator = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        let creator_submitted = submit_song(&mut env, &creator.token.access_token).await;
        approve_song(&mut env, &contributor.token.access_token, &creator_submitted).await;

        let target_submitted = submit_song(&mut env, &target_creator.token.access_token).await;
        let target_song_id =
            approve_song(&mut env, &contributor.token.access_token, &target_submitted).await;

        // 1. Comments: both creator (true) and listener (false) comment on target_song_id.
        for (token, content) in [
            (&creator.token.access_token, "创作者评论"),
            (&listener.token.access_token, "听众评论"),
        ] {
            env.api.set_token(token.clone());
            let _: CommentCreateResp = env
                .api
                .post(
                    "/comment/create",
                    &CommentCreateReq {
                        target_type: "song".to_string(),
                        target_id: target_song_id.0,
                        reply_to_id: None,
                        content: content.to_string(),
                        mentions: vec![],
                    },
                )
                .await
                .parse_resp()
                .await
                .unwrap();
        }

        let comments: CommentListResp = env
            .api
            .get_query(
                "/comment/list",
                &CommentListReq {
                    target_type: "song".to_string(),
                    target_id: target_song_id.0,
                    order: Some("newest".to_string()),
                    after_time: None,
                    after_comment_id: None,
                    limit: Some(20),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let comment_is_creator = |uid: UserId| {
            comments
                .threads
                .iter()
                .find_map(|t| t.comment.author.as_ref().filter(|a| a.uid == uid).map(|a| a.is_creator))
                .expect("comment author should exist")
        };
        assert!(comment_is_creator(creator.uid));
        assert!(!comment_is_creator(listener.uid));

        // 2. Moments + Mentions: both creator (true) and listener (false) post a moment mentioning target_creator.
        let mention_text = format!("hi @{}", target_creator.name);
        let mention_len = 1 + target_creator.name.encode_utf16().count() as u32;
        for token in [&creator.token.access_token, &listener.token.access_token] {
            env.api.set_token(token.clone());
            let _: MomentCreateResp = env
                .api
                .post(
                    "/moment/create",
                    &MomentCreateReq {
                        content: mention_text.clone(),
                        image_ids: vec![],
                        attachments: vec![],
                        mentions: vec![MentionInput {
                            uid: target_creator.uid,
                            offset: 3,
                            length: mention_len,
                        }],
                    },
                )
                .await
                .parse_resp()
                .await
                .unwrap();
        }

        let creator_moments: MomentListResp = env
            .api
            .get_query(
                "/moment/list_by_user",
                &ListByUserReq { user_id: creator.uid, cursor: None, limit: Some(10) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(creator_moments.items.len(), 1);
        assert!(creator_moments.items[0].author.is_creator);

        let listener_moments: MomentListResp = env
            .api
            .get_query(
                "/moment/list_by_user",
                &ListByUserReq { user_id: listener.uid, cursor: None, limit: Some(10) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(listener_moments.items.len(), 1);
        assert!(!listener_moments.items[0].author.is_creator);

        env.api.set_token(target_creator.token.access_token.clone());
        let mentions: ReceivedMentionsResp = env
            .api
            .get_query(
                "/message/received_mentions",
                &ReceivedMentionsReq { cursor: None, limit: Some(10) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let mention_is_creator = |uid: UserId| {
            mentions
                .items
                .iter()
                .find(|m| m.actor.uid == uid)
                .expect("mention actor should exist")
                .actor
                .is_creator
        };
        assert!(mention_is_creator(creator.uid));
        assert!(!mention_is_creator(listener.uid));

        // 3. Likes inbox: both creator (true) and listener (false) like target_song_id.
        for token in [&creator.token.access_token, &listener.token.access_token] {
            env.api.set_token(token.clone());
            env.api
                .post(
                    "/song/likes/like",
                    &LikeReq { song_id: target_song_id, playback_position_secs: None },
                )
                .await
                .parse_resp::<serde_json::Value>()
                .await
                .unwrap();
        }

        env.api.set_token(target_creator.token.access_token.clone());
        let likes: ReceivedLikesResp = env
            .api
            .get_query(
                "/message/received_likes",
                &ReceivedLikesReq { before_time: None, before_song_id: None, limit: Some(10) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(likes.items.len(), 1);
        let liker_is_creator = |uid: UserId| {
            likes.items[0]
                .latest_likers
                .iter()
                .find(|l| l.uid == uid)
                .expect("liker should exist")
                .is_creator
        };
        assert!(liker_is_creator(creator.uid));
        assert!(!liker_is_creator(listener.uid));

        // 4. Following list (PublicUserProfile via get_common_user_profile): creator (true) vs listener (false).
        for target_uid in [creator.uid, listener.uid] {
            env.api
                .post("/user/follow", &FollowReq { target_uid })
                .await
                .parse_resp::<serde_json::Value>()
                .await
                .unwrap();
        }
        let following: FollowingListResp = env
            .api
            .get_query("/user/following", &FollowingListReq { after: None, limit: 20 })
            .await
            .parse_resp()
            .await
            .unwrap();
        let following_is_creator = |uid: UserId| {
            following
                .items
                .iter()
                .find(|i| i.user.uid == uid)
                .expect("followed user should exist")
                .user
                .is_creator
        };
        assert!(following_is_creator(creator.uid));
        assert!(!following_is_creator(listener.uid));

        // 5. Banning creator suppresses is_creator in existing comments and moments too.
        ban_user(&env, creator.uid).await;

        let comments_after_ban: CommentListResp = env
            .api
            .get_query(
                "/comment/list",
                &CommentListReq {
                    target_type: "song".to_string(),
                    target_id: target_song_id.0,
                    order: Some("newest".to_string()),
                    after_time: None,
                    after_comment_id: None,
                    limit: Some(20),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let banned_comment_creator = comments_after_ban
            .threads
            .iter()
            .find_map(|t| t.comment.author.as_ref().filter(|a| a.uid == creator.uid).map(|a| a.is_creator))
            .expect("banned creator comment should still exist");
        assert!(!banned_comment_creator);

        let moments_after_ban: MomentListResp = env
            .api
            .get_query(
                "/moment/list_by_user",
                &ListByUserReq { user_id: creator.uid, cursor: None, limit: Some(10) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(moments_after_ban.items.len(), 1);
        assert!(!moments_after_ban.items[0].author.is_creator);
    })
    .await
}
