mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::publish_template;
use crate::common::{with_test_environment, CommonParse, TestEnvironment};
use hachimi_world_server::db::song::{ISongDao, SongDao, SongId};
use hachimi_world_server::db::user::{UserDao, UserId};
use hachimi_world_server::db::CrudDao;
use hachimi_world_server::service;
use hachimi_world_server::service::mention::MentionInput;
use hachimi_world_server::service::user::{CreatorInfo, PublicUserProfile, ROLE_COMMITTEE, ROLE_MAINTAINER};
use hachimi_world_server::web::routes::comment::{
    CreateReq as CommentCreateReq, CreateResp as CommentCreateResp, ListReq as CommentListReq,
    ListResp as CommentListResp,
};
use hachimi_world_server::web::routes::committee::{MemberReq, MembersResp};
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
    FollowReq, FollowersListResp, FollowingListReq, FollowingListResp, GetProfileReq,
};
use std::time::Duration;

async fn publish_and_approve(
    env: &mut TestEnvironment,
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

#[tokio::test]
async fn test_public_profile_creator_info_and_roles_lifecycle() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        // 1. Prime Redis profile cache BEFORE user becomes a creator to prove creator/role fields
        //    are never served stale from the 50-minute base profile cache.
        let initial = get_profile(&env, user.uid).await;
        assert!(!initial.is_creator);
        assert_eq!(initial.creator_info, None);
        assert!(initial.roles.is_empty());

        // Contributor profile shows maintainer role.
        let contrib_profile = get_profile(&env, contributor.uid).await;
        assert!(!contrib_profile.is_creator);
        assert_eq!(contrib_profile.creator_info, None);
        assert_eq!(contrib_profile.roles, vec![ROLE_MAINTAINER.to_string()]);

        // 2. Approve a random-JMID song => immediately becomes creator with jmid_prefix = None.
        let song1 = publish_and_approve(
            &mut env,
            &user.token.access_token,
            &contributor.token.access_token,
            None,
        )
        .await;

        let p_legacy = get_profile(&env, user.uid).await;
        assert!(p_legacy.is_creator);
        assert_eq!(p_legacy.creator_info, Some(CreatorInfo { jmid_prefix: None }));
        assert!(p_legacy.roles.is_empty());

        // 3. Submit a custom-prefix song; while pending, jmid_prefix must NOT be exposed yet.
        tokio::time::sleep(Duration::from_millis(100)).await;
        env.api.set_token(user.token.access_token.clone());
        let mut custom_req = publish_template(&env).await;
        custom_req.jmid = Some("JM-PRFL-001".to_string());
        let pending_resp: PublishResp = env
            .api
            .post("/publish/publish", &custom_req)
            .await
            .parse_resp()
            .await
            .unwrap();

        let p_pending = get_profile(&env, user.uid).await;
        assert!(p_pending.is_creator);
        assert_eq!(p_pending.creator_info, Some(CreatorInfo { jmid_prefix: None }));

        // 4. Approve the custom-prefix song => active jmid_prefix immediately exposed.
        env.api.set_token(contributor.token.access_token.clone());
        env.api
            .post(
                "/publish/review/approve",
                &ApproveReviewReq {
                    review_id: pending_resp.review_id,
                    comment: None,
                },
            )
            .await
            .parse_resp::<()>()
            .await
            .unwrap();
        let song2 = SongDao::get_by_display_id(&env.pool, &pending_resp.song_display_id)
            .await
            .unwrap()
            .unwrap()
            .id;

        let p_active = get_profile(&env, user.uid).await;
        assert!(p_active.is_creator);
        assert_eq!(
            p_active.creator_info,
            Some(CreatorInfo { jmid_prefix: Some("PRFL".to_string()) })
        );

        // 5. Hiding ALL songs immediately revokes is_creator / creator_info; restoring brings it back.
        let mut tx = env.pool.begin().await.unwrap();
        service::song::set_hidden(&mut tx, song1, true).await.unwrap();
        service::song::set_hidden(&mut tx, song2, true).await.unwrap();
        tx.commit().await.unwrap();

        let p_hidden = get_profile(&env, user.uid).await;
        assert!(!p_hidden.is_creator);
        assert_eq!(p_hidden.creator_info, None);

        let mut tx = env.pool.begin().await.unwrap();
        service::song::set_hidden(&mut tx, song2, false).await.unwrap();
        tx.commit().await.unwrap();

        let p_restored = get_profile(&env, user.uid).await;
        assert!(p_restored.is_creator);
        assert_eq!(
            p_restored.creator_info,
            Some(CreatorInfo { jmid_prefix: Some("PRFL".to_string()) })
        );

        // 6. Appoint as committee member => roles updated immediately on both profile & committee list.
        env.api.set_token(contributor.token.access_token.clone());
        env.api
            .post("/committee/appoint", &MemberReq { uid: user.uid })
            .await
            .parse_resp::<()>()
            .await
            .unwrap();

        let p_committee = get_profile(&env, user.uid).await;
        assert_eq!(p_committee.roles, vec![ROLE_COMMITTEE.to_string()]);

        let members: MembersResp = env.api.get("/committee/members").await.parse_resp().await.unwrap();
        assert_eq!(members.members.len(), 1);
        assert!(members.members[0].user.is_creator);
        assert_eq!(members.members[0].user.roles, vec![ROLE_COMMITTEE.to_string()]);
        let appointed_by = members.members[0].appointed_by.as_ref().unwrap();
        assert!(!appointed_by.is_creator);
        assert_eq!(appointed_by.roles, vec![ROLE_MAINTAINER.to_string()]);

        // 7. Banning the user suppresses is_creator, creator_info, and roles.
        let mut db_user = UserDao::get_by_id(&env.pool, user.uid).await.unwrap().unwrap();
        db_user.is_banned = true;
        UserDao::update_by_id(&env.pool, &db_user).await.unwrap();
        service::user::refresh_after_profile_change(&env.app_state, &db_user).await;

        let p_banned = get_profile(&env, user.uid).await;
        assert!(p_banned.is_banned);
        assert!(!p_banned.is_creator);
        assert_eq!(p_banned.creator_info, None);
        assert!(p_banned.roles.is_empty());

        let members_after_ban: MembersResp = env.api.get("/committee/members").await.parse_resp().await.unwrap();
        assert!(!members_after_ban.members[0].user.is_creator);
        assert!(members_after_ban.members[0].user.roles.is_empty());
    })
    .await
}

#[tokio::test]
async fn test_creator_flag_across_comments_moments_mentions_likes_and_follows() {
    with_test_environment(|mut env| async move {
        let creator = with_new_random_test_user(&mut env).await;
        let listener = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        let song_id = publish_and_approve(
            &mut env,
            &creator.token.access_token,
            &contributor.token.access_token,
            Some("JM-FEED-001"),
        )
        .await;

        // 1. Comments: creator's comment has is_creator = true, listener's has false.
        env.api.set_token(creator.token.access_token.clone());
        let _: CommentCreateResp = env
            .api
            .post(
                "/comment/create",
                &CommentCreateReq {
                    target_type: "song".to_string(),
                    target_id: song_id.0,
                    reply_to_id: None,
                    content: "创作者自评".to_string(),
                    mentions: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(listener.token.access_token.clone());
        let _: CommentCreateResp = env
            .api
            .post(
                "/comment/create",
                &CommentCreateReq {
                    target_type: "song".to_string(),
                    target_id: song_id.0,
                    reply_to_id: None,
                    content: "听众好评".to_string(),
                    mentions: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        let comments: CommentListResp = env
            .api
            .get_query(
                "/comment/list",
                &CommentListReq {
                    target_type: "song".to_string(),
                    target_id: song_id.0,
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
        let creator_comment = comments
            .threads
            .iter()
            .find(|t| t.comment.author.as_ref().is_some_and(|a| a.uid == creator.uid))
            .expect("creator comment should exist");
        let listener_comment = comments
            .threads
            .iter()
            .find(|t| t.comment.author.as_ref().is_some_and(|a| a.uid == listener.uid))
            .expect("listener comment should exist");
        assert!(creator_comment.comment.author.as_ref().unwrap().is_creator);
        assert!(!listener_comment.comment.author.as_ref().unwrap().is_creator);

        // 2. Moments + Mentions: creator posts a moment mentioning listener.
        env.api.set_token(creator.token.access_token.clone());
        let mention_text = format!("hi @{}", listener.name);
        let _: MomentCreateResp = env
            .api
            .post(
                "/moment/create",
                &MomentCreateReq {
                    content: mention_text,
                    image_ids: vec![],
                    attachments: vec![],
                    mentions: vec![MentionInput {
                        uid: listener.uid,
                        offset: 3,
                        length: 1 + listener.name.encode_utf16().count() as u32,
                    }],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        let moments: MomentListResp = env
            .api
            .get_query(
                "/moment/list_by_user",
                &ListByUserReq {
                    user_id: creator.uid,
                    cursor: None,
                    limit: Some(10),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(moments.items.len(), 1);
        assert!(moments.items[0].author.is_creator);

        env.api.set_token(listener.token.access_token.clone());
        let mentions: ReceivedMentionsResp = env
            .api
            .get_query(
                "/message/received_mentions",
                &ReceivedMentionsReq {
                    cursor: None,
                    limit: Some(10),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(mentions.items.len(), 1);
        assert!(mentions.items[0].actor.is_creator);

        // 3. Likes inbox: listener likes creator's song => liker.is_creator == false;
        //    also creator likes another user's song => liker.is_creator == true.
        let listener_song = publish_and_approve(
            &mut env,
            &listener.token.access_token,
            &contributor.token.access_token,
            None,
        )
        .await;
        env.api.set_token(creator.token.access_token.clone());
        env.api
            .post(
                "/song/likes/like",
                &LikeReq {
                    song_id: listener_song,
                    playback_position_secs: None,
                },
            )
            .await
            .parse_resp::<serde_json::Value>()
            .await
            .unwrap();

        env.api.set_token(listener.token.access_token.clone());
        let likes: ReceivedLikesResp = env
            .api
            .get_query(
                "/message/received_likes",
                &ReceivedLikesReq {
                    before_time: None,
                    before_song_id: None,
                    limit: Some(10),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(likes.items.len(), 1);
        assert_eq!(likes.items[0].latest_likers.len(), 1);
        assert!(likes.items[0].latest_likers[0].is_creator);

        // 4. Follow lists + batched follow flags on get_profile.
        env.api.set_token(listener.token.access_token.clone());
        env.api
            .post("/user/follow", &FollowReq { target_uid: creator.uid })
            .await
            .parse_resp::<serde_json::Value>()
            .await
            .unwrap();
        env.api.set_token(creator.token.access_token.clone());
        env.api
            .post("/user/follow", &FollowReq { target_uid: listener.uid })
            .await
            .parse_resp::<serde_json::Value>()
            .await
            .unwrap();

        env.api.set_token(listener.token.access_token.clone());
        let following: FollowingListResp = env
            .api
            .get_query("/user/following", &FollowingListReq { after: None, limit: 20 })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(following.items.len(), 1);
        assert!(following.items[0].user.is_creator);
        assert_eq!(
            following.items[0].user.creator_info,
            Some(CreatorInfo { jmid_prefix: Some("FEED".to_string()) })
        );

        let followers: FollowersListResp = env
            .api
            .get_query("/user/followers", &FollowingListReq { after: None, limit: 20 })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(followers.items.len(), 1);
        assert!(followers.items[0].user.is_creator);

        let viewed_creator = get_profile(&env, creator.uid).await;
        assert_eq!(viewed_creator.is_following, Some(true));
        assert_eq!(viewed_creator.is_followed_by, Some(true));
        assert!(viewed_creator.is_creator);
    })
    .await
}
