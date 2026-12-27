use hachimi_world_server::db::song::SongId;
mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::create_approved_song;
use crate::common::song::create_tags;
use crate::common::{assert_is_err, assert_is_ok, CommonParse};
use crate::common::{with_test_environment, TestEnvironment};
use hachimi_world_server::web::routes::song::{
    DetailReq,
    DetailResp,
    LikeReq,
    LikeStatusResp,
    MyLikesReq,
    MyLikesResp,
    PageByUserReq,
    RecentReq,
    RecentResp,
    SearchReq,
    SearchResp,
    TagSearchReq,
    TagSearchResp,
};

/// Helper: creates a user, a contributor, and an approved song. Returns the song and both tokens.
async fn setup_song(env: &mut TestEnvironment) -> (
    common::auth::TestUser,
    common::auth::TestUser,
    common::publish::ApprovedSong,
) {
    let owner = with_new_random_test_user(env).await;
    let contributor = with_test_contributor_user(env).await;

    let owner_token = owner.token.access_token.clone();
    let contributor_token = contributor.token.access_token.clone();

    let song = create_approved_song(
        env,
        &owner_token,
        &contributor_token,
        "Test Song",
    ).await;

    env.api.set_token(owner_token);
    (owner, contributor, song)
}

#[tokio::test]
async fn test_get_song_detail() {
    with_test_environment(|mut env| async move {
        let (_owner, _contributor, song) = setup_song(&mut env).await;

        // Fetch detail by JMID
        let resp: DetailResp = env.api
            .get_query("/song/detail", &DetailReq { id: song.jmid.clone() })
            .await.parse_resp().await.unwrap();

        assert_eq!(resp.id, song.id);
        assert!(resp.title.starts_with("Test Song-"));
        assert!(resp.subtitle.starts_with("subtitle-"));
    }).await;
}

#[tokio::test]
async fn test_get_recent_songs() {
    with_test_environment(|mut env| async move {
        let owner = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;
        let owner_token = owner.token.access_token.clone();
        let contributor_token = contributor.token.access_token.clone();

        // Create 5 approved songs
        let mut song_ids = Vec::new();
        for i in 0..5 {
            let song = create_approved_song(
                &mut env,
                &owner_token,
                &contributor_token,
                &format!("Recent Song {i}"),
            ).await;
            song_ids.push(song.id);
        }

        // Fetch recent songs (no params = default pagination)
        let resp: RecentResp = env.api
            .get_query("/song/recent_v2", &RecentReq { cursor: None, limit: None, after: None })
            .await.parse_resp().await.unwrap();

        assert!(!resp.songs.is_empty(), "Should have recent songs");

        // Verify at least one of our songs appears (newest first, so song 4 should be first)
        let recent_ids: Vec<SongId> = resp.songs.iter().map(|s| s.id).collect();
        assert!(recent_ids.iter().any(|id| song_ids.contains(id)),
            "Created songs should appear in recent");

        // Test cursor-based pagination with limit=2
        let page1: RecentResp = env.api
            .get_query("/song/recent_v2", &RecentReq { cursor: None, limit: Some(2), after: None })
            .await.parse_resp().await.unwrap();
        assert_eq!(page1.songs.len(), 2, "First page should have 2 songs");

        if let Some(last) = page1.songs.last() {
            let page2: RecentResp = env.api
                .get_query("/song/recent_v2", &RecentReq {
                    cursor: Some(last.create_time),
                    limit: Some(2),
                    after: None,
                })
                .await.parse_resp().await.unwrap();

            // No overlap between pages
            let page2_ids: std::collections::HashSet<SongId> = page2.songs.iter().map(|s| s.id).collect();
            assert!(page1.songs.iter().all(|s| !page2_ids.contains(&s.id)),
                "Pages should not overlap");
        }
    }).await;
}

#[tokio::test]
async fn test_get_recommend_songs() {
    with_test_environment(|mut env| async move {
        let (_owner, _contributor, _song) = setup_song(&mut env).await;
        create_tags(&env.api).await;

        let resp: RecentResp = env.api.get("/song/recommend")
            .await.parse_resp().await.unwrap();
        // Recommend may return empty if the algorithm doesn't pick our songs,
        // but with tags created it should have candidates.
        // Just verify the endpoint returns a valid response (no panic/error).
        let _ = resp;
    }).await;
}

#[tokio::test]
async fn test_get_weekly_hot_songs() {
    with_test_environment(|mut env| async move {
        let (_owner, _contributor, _song) = setup_song(&mut env).await;

        let resp: RecentResp = env.api.get("/song/hot/weekly")
            .await.parse_resp().await.unwrap();
        // Just verify the endpoint returns a valid response (no panic/error).
        let _ = resp;
    }).await;
}

#[tokio::test]
async fn test_search() {
    with_test_environment(|mut env| async move {
        let owner = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;
        let owner_token = owner.token.access_token.clone();
        let contributor_token = contributor.token.access_token.clone();

        // Create a song with a distinctive searchable word in the title
        let unique_word = format!("ZQX{}", uuid::Uuid::new_v4().simple().to_string().replace('-', ""));
        let song_title = format!("{unique_word}Song");
        let song = create_approved_song(
            &mut env,
            &owner_token,
            &contributor_token,
            &song_title,
        ).await;

        // Poll until the song is searchable (Meilisearch indexing is async)
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let search_result: SearchResp = env.api.get_query("/song/search", &SearchReq {
                q: unique_word.clone(),
                limit: Some(10),
                offset: Some(0),
                filter: None,
                sort_by: None,
            }).await.parse_resp().await.unwrap();

            if search_result.hits.iter().any(|h| h.id == song.id) {
                return; // Success
            }

            assert!(
                std::time::Instant::now() < deadline,
                "Song {} ('{song_title}') was not searchable for query '{unique_word}' within timeout",
                song.id
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }).await;
}

#[tokio::test]
async fn test_create_and_search_tags() {
    with_test_environment(|mut env| async move {
        let _user = with_new_random_test_user(&mut env).await;
        create_tags(&env.api).await;

        // Search for a partial tag name
        let resp: TagSearchResp = env.api
            .get_query("/song/tag/search", &TagSearchReq { query: "原教".to_string() })
            .await.parse_resp().await.unwrap();

        let first_tag = resp.result.first().unwrap();
        assert_eq!("原教旨", first_tag.name);
        assert_eq!(None, first_tag.description);
    }).await;
}

#[tokio::test]
async fn test_page_by_users() {
    with_test_environment(|mut env| async move {
        let owner = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;
        let owner_token = owner.token.access_token.clone();
        let contributor_token = contributor.token.access_token.clone();

        // Create 3 songs as the owner
        let mut song_ids = Vec::new();
        for i in 0..3 {
            let song = create_approved_song(
                &mut env,
                &owner_token,
                &contributor_token,
                &format!("User Song {i}"),
            ).await;
            song_ids.push(song.id);
        }
        env.api.set_token(owner_token);

        // Test first page (page=0, size=2)
        let resp: RecentResp = env.api.get_query("/song/page_by_user", &PageByUserReq {
            user_id: owner.uid,
            page: Some(0),
            size: Some(2),
        }).await.parse_resp().await.unwrap();

        assert_eq!(resp.songs.len(), 2, "First page should have 2 songs");
        assert!(resp.songs.iter().all(|s| s.uploader_uid == owner.uid),
            "All songs should belong to the owner");

        // Test second page (page=1, size=2)
        let resp2: RecentResp = env.api.get_query("/song/page_by_user", &PageByUserReq {
            user_id: owner.uid,
            page: Some(1),
            size: Some(2),
        }).await.parse_resp().await.unwrap();

        assert!(!resp2.songs.is_empty(), "Second page should have remaining songs");

        // Assert no overlap between pages
        let resp2_ids: std::collections::HashSet<SongId> = resp2.songs.iter().map(|s| s.id).collect();
        assert!(resp.songs.iter().all(|s| !resp2_ids.contains(&s.id)),
            "Pages should not overlap");
    }).await;
}

#[tokio::test]
async fn test_likes() {
    with_test_environment(|mut env| async move {
        let (_owner, _contributor, song) = setup_song(&mut env).await;

        let like_req = LikeReq {
            song_id: song.id,
            playback_position_secs: Some(123),
        };

        // Like
        assert_is_ok(env.api.post("/song/likes/like", &like_req).await).await;

        // Check liked status
        let status: LikeStatusResp = env.api
            .get_query("/song/likes/status", &like_req).await
            .parse_resp().await.unwrap();
        assert!(status.liked, "song should be liked after /like");

        // Check my likes page
        let page: MyLikesResp = env.api
            .get_query("/song/likes/page_my_likes", &MyLikesReq { page_index: 0, page_size: 10 })
            .await.parse_resp().await.unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.data.len(), 1);
        assert_eq!(page.data[0].song_data.id, song.id);

        // Unlike
        assert_is_ok(env.api.post("/song/likes/unlike", &like_req).await).await;

        // Check unliked status
        let status: LikeStatusResp = env.api
            .get_query("/song/likes/status", &like_req).await
            .parse_resp().await.unwrap();
        assert!(!status.liked, "song should be unliked after /unlike");

        // Check my likes page is empty
        let page: MyLikesResp = env.api
            .get_query("/song/likes/page_my_likes", &MyLikesReq { page_index: 0, page_size: 10 })
            .await.parse_resp().await.unwrap();
        assert_eq!(page.total, 0);
        assert!(page.data.is_empty());
    }).await;
}

#[tokio::test]
async fn test_likes_validation() {
    with_test_environment(|mut env| async move {
        let _user = with_new_random_test_user(&mut env).await;

        let invalid_index = env.api
            .get_query("/song/likes/page_my_likes", &MyLikesReq { page_index: -1, page_size: 10 })
            .await;
        assert_is_err(invalid_index).await;

        let invalid_size = env.api
            .get_query("/song/likes/page_my_likes", &MyLikesReq { page_index: 0, page_size: 0 })
            .await;
        assert_is_err(invalid_size).await;
    }).await;
}

#[tokio::test]
async fn test_song_set_private_and_visibility_isolation() {
    use crate::common::publish::publish_template;
    use hachimi_world_server::service::moment::{
        AttachmentInput, AttachmentView, KnownAttachment, MomentItem,
    };
    use hachimi_world_server::service::user::PublicUserProfile;
    use hachimi_world_server::web::routes::comment::{
        CreateReq as CommentCreateReq, CreateResp as CommentCreateResp, ListReq as CommentListReq,
        ListResp as CommentListResp,
    };
    use hachimi_world_server::web::routes::moment::{
        CreateReq as MomentCreateReq, CreateResp as MomentCreateResp, MomentIdReq,
    };
    use hachimi_world_server::web::routes::play_history::{CursorReq, CursorResp, TouchReq};
    use hachimi_world_server::web::routes::playlist::{
        AddSongReq, CreatePlaylistReq, CreatePlaylistResp, DetailReq as PlaylistDetailReq,
        DetailResp as PlaylistDetailResp,
    };
    use hachimi_world_server::web::routes::publish::review::ApproveReviewReq;
    use hachimi_world_server::web::routes::publish::{ChangeJmidReq, ModifyReq, ModifyResp};
    use hachimi_world_server::web::routes::report::SubmitReq as ReportSubmitReq;
    use hachimi_world_server::web::routes::song::{
        DetailByIdReq, PageByUserResp, PreviewPlayReq, SetPrivateReq,
    };
    use hachimi_world_server::web::routes::user::GetProfileReq;
    use serde_json::json;

    with_test_environment(|mut env| async move {
        let (owner, contributor, song) = setup_song(&mut env).await;
        let fan = with_new_random_test_user(&mut env).await;
        let stranger = with_new_random_test_user(&mut env).await;

        // Fan likes, adds to playlist, plays, and comments while public.
        env.api.set_token(fan.token.access_token.clone());
        assert_is_ok(
            env.api
                .post(
                    "/song/likes/like",
                    &LikeReq {
                        song_id: song.id,
                        playback_position_secs: Some(10),
                    },
                )
                .await,
        )
        .await;
        let playlist: CreatePlaylistResp = env
            .api
            .post(
                "/playlist/create",
                &CreatePlaylistReq {
                    name: "Favorites".into(),
                    description: None,
                    is_public: true,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_is_ok(
            env.api
                .post(
                    "/playlist/add_song",
                    &AddSongReq {
                        playlist_id: playlist.id,
                        song_id: song.id,
                    },
                )
                .await,
        )
        .await;
        assert_is_ok(
            env.api
                .post(
                    "/play_history/touch",
                    &TouchReq {
                        song_id: song.id,
                        source: None,
                        source_extra: None,
                    },
                )
                .await,
        )
        .await;
        let _: CommentCreateResp = env
            .api
            .post(
                "/comment/create",
                &CommentCreateReq {
                    target_type: "song".into(),
                    target_id: song.id.0,
                    content: "好听".into(),
                    reply_to_id: None,
                    mentions: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let fan_moment: MomentItem = env
            .api
            .post(
                "/moment/create",
                &MomentCreateReq {
                    content: "安利这首好歌".into(),
                    image_ids: vec![],
                    attachments: vec![AttachmentInput {
                        kind: "song".into(),
                        data: json!({ "id": song.id }),
                    }],
                    mentions: vec![],
                },
            )
            .await
            .parse_resp::<MomentCreateResp>()
            .await
            .unwrap()
            .moment
            .expect("moment published immediately");
        assert!(matches!(
            fan_moment.attachments.as_slice(),
            [AttachmentView::Known(KnownAttachment::Song(Some(s)))] if s.id == song.id
        ));

        // Warm visitor page_by_user cache before making the song private.
        let public_before: PageByUserResp = env
            .api
            .get_query(
                "/song/page_by_user",
                &PageByUserReq {
                    user_id: owner.uid,
                    page: Some(0),
                    size: Some(20),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(public_before.total, 1);
        assert_eq!(public_before.songs.len(), 1);
        assert!(!public_before.songs[0].is_private);

        let profile_before: PublicUserProfile = env
            .api
            .get_query("/user/profile", &GetProfileReq { uid: owner.uid })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(profile_before.is_creator);

        // Missing song returns not_found; non-owner gets permission_denied.
        env.api.set_token(owner.token.access_token.clone());
        let missing = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: SongId(999_999),
                    is_private: true,
                },
            )
            .await
            .parse_resp::<DetailResp>()
            .await
            .unwrap_err();
        assert_eq!(missing.code, "not_found");

        env.api.set_token(fan.token.access_token.clone());
        let denied = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: true,
                },
            )
            .await
            .parse_resp::<DetailResp>()
            .await
            .unwrap_err();
        assert_eq!(denied.code, "permission_denied");

        // Submit an in-flight `TYPE_MODIFY` review WHILE THE SONG IS STILL PUBLIC (`snapshot.song.is_private == false`),
        // then switch `is_private = true` before review approval to test true SQL column write isolation!
        env.api.set_token(owner.token.access_token.clone());
        let template = publish_template(&env).await;
        let pending_modify_from_public: ModifyResp = env
            .api
            .post(
                "/publish/modify",
                &ModifyReq {
                    song_id: song.id,
                    song_temp_id: None,
                    cover_temp_id: None,
                    title: template.title.clone(),
                    subtitle: "Queued Before Hiding".into(),
                    description: template.description.clone(),
                    lyrics: template.lyrics.clone(),
                    tag_ids: template.tag_ids.clone(),
                    creation_info: template.creation_info.clone(),
                    production_crew: template.production_crew.clone(),
                    external_links: template.external_links.clone(),
                    explicit: false,
                    comment: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        // Owner marks song as private ("only visible to me") while the public-snapshot review is still pending.
        let priv_detail: DetailResp = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: true,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(priv_detail.is_private);
        assert!(!priv_detail.is_hidden);

        // Owner still reads detail, own page_by_user, and historical comments.
        let owner_detail: DetailResp = env
            .api
            .get_query("/song/detail", &DetailReq { id: song.jmid.clone() })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(owner_detail.is_private);
        let owner_page: PageByUserResp = env
            .api
            .get_query(
                "/song/page_by_user",
                &PageByUserReq {
                    user_id: owner.uid,
                    page: Some(0),
                    size: Some(20),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(owner_page.total, 1);
        assert_eq!(owner_page.songs.len(), 1);
        assert!(owner_page.songs[0].is_private);
        let owner_comments: CommentListResp = env
            .api
            .get_query(
                "/comment/list",
                &CommentListReq {
                    target_type: "song".into(),
                    target_id: song.id.0,
                    order: None,
                    after_time: None,
                    after_comment_id: None,
                    limit: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(owner_comments.threads.len(), 1);

        // Creator badge drops when the user's only song becomes private.
        let profile_private: PublicUserProfile = env
            .api
            .get_query("/user/profile", &GetProfileReq { uid: owner.uid })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(!profile_private.is_creator);

        // Anonymous & other users cannot read detail, discover, search, comment, like, report, or touch play.
        env.api.clear_token();
        assert_eq!(
            env.api
                .get_query("/song/detail", &DetailReq { id: song.jmid.clone() })
                .await
                .parse_resp::<DetailResp>()
                .await
                .unwrap_err()
                .code,
            "not_found"
        );
        assert_eq!(
            env.api
                .get_query("/song/detail_by_id", &DetailByIdReq { id: song.id })
                .await
                .parse_resp::<DetailResp>()
                .await
                .unwrap_err()
                .code,
            "not_found"
        );
        let anon_page: PageByUserResp = env
            .api
            .get_query(
                "/song/page_by_user",
                &PageByUserReq {
                    user_id: owner.uid,
                    page: Some(0),
                    size: Some(20),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(anon_page.total, 0);
        assert!(anon_page.songs.is_empty());

        let recent: RecentResp = env
            .api
            .get_query(
                "/song/recent_v2",
                &RecentReq {
                    cursor: None,
                    limit: None,
                    after: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(recent.songs.iter().all(|s| s.id != song.id));

        // Wait briefly for Meilisearch delete task to settle, then verify search omits it.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let search: SearchResp = env
            .api
            .get_query(
                "/song/search",
                &SearchReq {
                    q: "Test Song".into(),
                    limit: Some(10),
                    offset: Some(0),
                    filter: None,
                    sort_by: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(search.hits.iter().all(|s| s.id != song.id));

        assert_is_err(
            env.api
                .post_raw("/song/preview_play")
                .header("X-Real-IP", "198.51.100.7")
                .json(&PreviewPlayReq {
                    song_id: song.id,
                    referrer_kind: None,
                })
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_is_err(
            env.api
                .post_raw("/play_history/touch_anonymous")
                .header("X-Real-IP", "198.51.100.7")
                .json(&TouchReq {
                    song_id: song.id,
                    source: None,
                    source_extra: None,
                })
                .send()
                .await
                .unwrap(),
        )
        .await;

        // Fan sees unavailable placeholders in playlist & likes, and play history omits it.
        env.api.set_token(fan.token.access_token.clone());
        let pl_detail: PlaylistDetailResp = env
            .api
            .get_query("/playlist/detail", &PlaylistDetailReq { id: playlist.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(pl_detail.songs.is_empty());
        assert_eq!(pl_detail.unavailable_songs.len(), 1);
        assert_eq!(pl_detail.unavailable_songs[0].song_id, song.id);

        let likes_page: MyLikesResp = env
            .api
            .get_query(
                "/song/likes/page_my_likes",
                &MyLikesReq {
                    page_index: 0,
                    page_size: 20,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(likes_page.data.is_empty());
        assert_eq!(likes_page.unavailable.len(), 1);
        assert_eq!(likes_page.unavailable[0].song_id, song.id);

        let history: CursorResp = env
            .api
            .get_query("/play_history/cursor", &CursorReq { cursor: None, size: 20 })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(history.list.iter().all(|h| h.song_info.id != song.id));

        // Existing moment degrades its song attachment to `KnownAttachment::Song(None)`.
        let moment_while_private: MomentItem = env
            .api
            .get_query("/moment/detail", &MomentIdReq { moment_id: fan_moment.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(matches!(
            moment_while_private.attachments.as_slice(),
            [AttachmentView::Known(KnownAttachment::Song(None))]
        ));

        // Stranger cannot like, add to playlist, attach to moment, comment, list comments, touch play, or report.
        env.api.set_token(stranger.token.access_token.clone());
        let stranger_pl: CreatePlaylistResp = env
            .api
            .post(
                "/playlist/create",
                &CreatePlaylistReq {
                    name: "Stranger List".into(),
                    description: None,
                    is_public: true,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let stranger_add_err = env
            .api
            .post(
                "/playlist/add_song",
                &AddSongReq {
                    playlist_id: stranger_pl.id,
                    song_id: song.id,
                },
            )
            .await
            .parse_resp::<()>()
            .await
            .unwrap_err();
        assert_eq!(stranger_add_err.code, "song_not_found");

        let moment_attach_err = env
            .api
            .post(
                "/moment/create",
                &MomentCreateReq {
                    content: "试着挂载私密歌".into(),
                    image_ids: vec![],
                    attachments: vec![AttachmentInput {
                        kind: "song".into(),
                        data: json!({ "id": song.id }),
                    }],
                    mentions: vec![],
                },
            )
            .await
            .parse_resp::<MomentCreateResp>()
            .await
            .unwrap_err();
        assert_eq!(moment_attach_err.code, "invalid_attachment");

        assert_is_err(
            env.api
                .post(
                    "/song/likes/like",
                    &LikeReq {
                        song_id: song.id,
                        playback_position_secs: None,
                    },
                )
                .await,
        )
        .await;
        assert_is_err(
            env.api
                .post(
                    "/play_history/touch",
                    &TouchReq {
                        song_id: song.id,
                        source: None,
                        source_extra: None,
                    },
                )
                .await,
        )
        .await;
        assert_is_err(
            env.api
                .get_query(
                    "/comment/list",
                    &CommentListReq {
                        target_type: "song".into(),
                        target_id: song.id.0,
                        order: None,
                        after_time: None,
                        after_comment_id: None,
                        limit: None,
                    },
                )
                .await,
        )
        .await;
        assert_is_err(
            env.api
                .post(
                    "/comment/create",
                    &CommentCreateReq {
                        target_type: "song".into(),
                        target_id: song.id.0,
                        content: "偷听".into(),
                        reply_to_id: None,
                        mentions: vec![],
                    },
                )
                .await,
        )
        .await;
        assert_is_err(
            env.api
                .post(
                    "/report/submit",
                    &ReportSubmitReq {
                        target_type: "song".into(),
                        target_id: song.id.0,
                        reason: "spam".into(),
                        detail: None,
                    },
                )
                .await,
        )
        .await;

        // Even the owner cannot attach a private song to a public square moment, and adding their own
        // private song to an auto-cover playlist never leaks the private song's cover art as `cover_url`.
        env.api.set_token(owner.token.access_token.clone());
        let owner_moment_err = env
            .api
            .post(
                "/moment/create",
                &MomentCreateReq {
                    content: "作者自己发私密歌动态".into(),
                    image_ids: vec![],
                    attachments: vec![AttachmentInput {
                        kind: "song".into(),
                        data: json!({ "id": song.id }),
                    }],
                    mentions: vec![],
                },
            )
            .await
            .parse_resp::<MomentCreateResp>()
            .await
            .unwrap_err();
        assert_eq!(owner_moment_err.code, "invalid_attachment");

        let owner_pl: CreatePlaylistResp = env
            .api
            .post(
                "/playlist/create",
                &CreatePlaylistReq {
                    name: "Owner Auto Cover".into(),
                    description: None,
                    is_public: true,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_is_ok(
            env.api
                .post(
                    "/playlist/add_song",
                    &AddSongReq {
                        playlist_id: owner_pl.id,
                        song_id: song.id,
                    },
                )
                .await,
        )
        .await;
        let owner_pl_detail: PlaylistDetailResp = env
            .api
            .get_query("/playlist/detail", &PlaylistDetailReq { id: owner_pl.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(
            owner_pl_detail.playlist_info.cover_url, None,
            "auto-cover playlist must not leak a private song's cover art"
        );

        // Race A: Approving the earlier in-flight review (whose snapshot had `is_private = false`)
        // MUST NOT overwrite `is_private = true` back to `false` or re-index the song into Meilisearch!
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post(
                    "/publish/review/approve",
                    &ApproveReviewReq {
                        review_id: pending_modify_from_public.review_id,
                        comment: None,
                    },
                )
                .await,
        )
        .await;

        env.api.clear_token();
        assert_is_err(
            env.api
                .get_query("/song/detail", &DetailReq { id: song.jmid.clone() })
                .await,
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let search_after_race_a: SearchResp = env
            .api
            .get_query(
                "/song/search",
                &SearchReq {
                    q: "Test Song".into(),
                    limit: Some(10),
                    offset: Some(0),
                    filter: None,
                    sort_by: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(
            search_after_race_a.hits.iter().all(|s| s.id != song.id),
            "approving an older public-snapshot review must not re-index a private song"
        );

        env.api.set_token(owner.token.access_token.clone());
        let after_race_a: DetailResp = env
            .api
            .get_query("/song/detail", &DetailReq { id: song.jmid.clone() })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(after_race_a.is_private);
        assert_eq!(after_race_a.subtitle, "Queued Before Hiding");

        // Changing JMID while private evicts the old JMID cache key, preserves `is_private = true`,
        // and keeps the private song out of Meilisearch.
        sqlx::query(
            "UPDATE creators SET jmid_prefix = 'PRVT', active = true WHERE user_id = $1",
        )
        .bind(owner.uid)
        .execute(&env.pool)
        .await
        .unwrap();
        let old_jmid = song.jmid.clone();
        let new_jmid = "JM-PRVT-001".to_string();
        assert_is_ok(
            env.api
                .post(
                    "/publish/change_jmid",
                    &ChangeJmidReq {
                        song_id: song.id,
                        old_jmid: old_jmid.clone(),
                        new_jmid: new_jmid.clone(),
                    },
                )
                .await,
        )
        .await;
        assert_eq!(
            env.api
                .get_query("/song/detail", &DetailReq { id: old_jmid })
                .await
                .parse_resp::<DetailResp>()
                .await
                .unwrap_err()
                .code,
            "not_found"
        );
        let owner_new_jmid: DetailResp = env
            .api
            .get_query("/song/detail", &DetailReq { id: new_jmid.clone() })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(owner_new_jmid.is_private);
        assert_eq!(owner_new_jmid.display_id, new_jmid);
        env.api.clear_token();
        assert_is_err(
            env.api
                .get_query("/song/detail", &DetailReq { id: new_jmid.clone() })
                .await,
        )
        .await;

        // Race B: Submit a `TYPE_MODIFY` review WHILE PRIVATE (`snapshot.song.is_private == true`),
        // restore public BEFORE approval, then approve -> must stay public and searchable!
        env.api.set_token(owner.token.access_token.clone());
        let pending_modify_from_private: ModifyResp = env
            .api
            .post(
                "/publish/modify",
                &ModifyReq {
                    song_id: song.id,
                    song_temp_id: None,
                    cover_temp_id: None,
                    title: template.title.clone(),
                    subtitle: "Queued While Private".into(),
                    description: template.description.clone(),
                    lyrics: template.lyrics.clone(),
                    tag_ids: template.tag_ids.clone(),
                    creation_info: template.creation_info.clone(),
                    production_crew: template.production_crew.clone(),
                    external_links: template.external_links.clone(),
                    explicit: false,
                    comment: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        // Restoring public visibility makes everything immediately visible again.
        let restored: DetailResp = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: false,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(!restored.is_private);

        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post(
                    "/publish/review/approve",
                    &ApproveReviewReq {
                        review_id: pending_modify_from_private.review_id,
                        comment: None,
                    },
                )
                .await,
        )
        .await;

        env.api.clear_token();
        let pub_detail: DetailResp = env
            .api
            .get_query("/song/detail", &DetailReq { id: new_jmid.clone() })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(!pub_detail.is_private);
        assert_eq!(pub_detail.subtitle, "Queued While Private");

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let search_after_race_b: SearchResp = env
            .api
            .get_query(
                "/song/search",
                &SearchReq {
                    q: "Test Song".into(),
                    limit: Some(10),
                    offset: Some(0),
                    filter: None,
                    sort_by: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(
            search_after_race_b.hits.iter().any(|s| s.id == song.id),
            "restored public song must remain searchable after approving an older private-snapshot review"
        );

        let profile_restored: PublicUserProfile = env
            .api
            .get_query("/user/profile", &GetProfileReq { uid: owner.uid })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(profile_restored.is_creator);

        env.api.set_token(fan.token.access_token.clone());
        let pl_restored: PlaylistDetailResp = env
            .api
            .get_query("/playlist/detail", &PlaylistDetailReq { id: playlist.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(pl_restored.songs.len(), 1);
        assert!(pl_restored.unavailable_songs.is_empty());

        let moment_restored: MomentItem = env
            .api
            .get_query("/moment/detail", &MomentIdReq { moment_id: fan_moment.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(matches!(
            moment_restored.attachments.as_slice(),
            [AttachmentView::Known(KnownAttachment::Song(Some(s)))] if s.id == song.id
        ));
    })
    .await;
}

#[tokio::test]
async fn test_song_private_and_moderation_hide_orthogonality() {
    use crate::common::publish::publish_template;
    use hachimi_world_server::web::routes::committee::MemberReq;
    use hachimi_world_server::web::routes::publish::review::ApproveReviewReq;
    use hachimi_world_server::web::routes::publish::{ModifyReq, ModifyResp};
    use hachimi_world_server::web::routes::report::{
        ResolveReq, ResolveResp, SubmitReq as ReportSubmitReq, SubmitResp as ReportSubmitResp,
    };
    use hachimi_world_server::web::routes::song::{DetailByIdReq, SetPrivateReq};

    with_test_environment(|mut env| async move {
        let (owner, contributor, song) = setup_song(&mut env).await;
        let reporter = with_new_random_test_user(&mut env).await;
        let committee_member = with_new_random_test_user(&mut env).await;
        let bystander = with_new_random_test_user(&mut env).await;

        // Appoint a committee member.
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post("/committee/appoint", &MemberReq { uid: committee_member.uid })
                .await,
        )
        .await;

        // Negative security boundary: WITHOUT a `report_cases` row, neither committee members nor
        // contributors may snoop on a creator's private song!
        env.api.set_token(owner.token.access_token.clone());
        let _: DetailResp = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: true,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        for privileged_token in [
            committee_member.token.access_token.clone(),
            contributor.token.access_token.clone(),
        ] {
            env.api.set_token(privileged_token);
            assert_eq!(
                env.api
                    .get_query("/song/detail", &DetailReq { id: song.jmid.clone() })
                    .await
                    .parse_resp::<DetailResp>()
                    .await
                    .unwrap_err()
                    .code,
                "not_found"
            );
            assert_eq!(
                env.api
                    .get_query("/song/detail_by_id", &DetailByIdReq { id: song.id })
                    .await
                    .parse_resp::<DetailResp>()
                    .await
                    .unwrap_err()
                    .code,
                "not_found"
            );
        }

        // Owner restores public visibility; now a reporter submits a report while public.
        env.api.set_token(owner.token.access_token.clone());
        let _: DetailResp = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: false,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(reporter.token.access_token.clone());
        let report: ReportSubmitResp = env
            .api
            .post(
                "/report/submit",
                &ReportSubmitReq {
                    target_type: "song".into(),
                    target_id: song.id.0,
                    reason: "copyright".into(),
                    detail: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Owner panics and sets `is_private = true` before moderation handles the case.
        env.api.set_token(owner.token.access_token.clone());
        let priv_resp: DetailResp = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: true,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(priv_resp.is_private);

        // Bystander gets not_found, but committee member & contributor CAN still fetch detail to inspect evidence!
        env.api.set_token(bystander.token.access_token.clone());
        assert_is_err(
            env.api
                .get_query("/song/detail", &DetailReq { id: song.jmid.clone() })
                .await,
        )
        .await;

        env.api.set_token(committee_member.token.access_token.clone());
        let member_view: DetailResp = env
            .api
            .get_query("/song/detail", &DetailReq { id: song.jmid.clone() })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(member_view.id, song.id);
        assert!(member_view.is_private);

        // Contributor upholds the report and applies platform `hide`.
        env.api.set_token(contributor.token.access_token.clone());
        let _: ResolveResp = env
            .api
            .post(
                "/report/resolve",
                &ResolveReq {
                    target_type: "song".into(),
                    target_id: song.id.0,
                    verdict: "agree".into(),
                    note: Some("confirmed".into()),
                    content_actions: vec!["hide".into()],
                    author_reason: Some("侵权内容需修改".into()),
                    ignore_reports: false,
                    up_to_report_id: report.report_id,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        // While hidden by platform moderation, owner cannot toggle `is_private` to bypass or confuse state.
        env.api.set_token(owner.token.access_token.clone());
        let blocked_toggle = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: false,
                },
            )
            .await
            .parse_resp::<DetailResp>()
            .await
            .unwrap_err();
        assert_eq!(blocked_toggle.code, "song_is_hidden");

        // Owner submits a modification and contributor approves: platform `is_hidden` lifts,
        // while uploader's `is_private` remains `true` (never forcibly exposed!).
        let template = publish_template(&env).await;
        let modified: ModifyResp = env
            .api
            .post(
                "/publish/modify",
                &ModifyReq {
                    song_id: song.id,
                    song_temp_id: None,
                    cover_temp_id: None,
                    title: template.title.clone(),
                    subtitle: "Fixed Copyright".into(),
                    description: template.description.clone(),
                    lyrics: template.lyrics.clone(),
                    tag_ids: template.tag_ids.clone(),
                    creation_info: template.creation_info.clone(),
                    production_crew: template.production_crew.clone(),
                    external_links: template.external_links.clone(),
                    explicit: false,
                    comment: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post(
                    "/publish/review/approve",
                    &ApproveReviewReq {
                        review_id: modified.review_id,
                        comment: None,
                    },
                )
                .await,
        )
        .await;

        // Still private to outsiders!
        env.api.set_token(bystander.token.access_token.clone());
        assert_is_err(
            env.api
                .get_query("/song/detail_by_id", &DetailByIdReq { id: song.id })
                .await,
        )
        .await;

        // Owner sees `is_hidden == false && is_private == true`, accurate notification, and can now restore public!
        env.api.set_token(owner.token.access_token.clone());
        let after_lift: DetailResp = env
            .api
            .get_query("/song/detail_by_id", &DetailByIdReq { id: song.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(!after_lift.is_hidden);
        assert!(after_lift.is_private);

        let notif_body: String = sqlx::query_scalar(
            "SELECT body FROM notifications WHERE recipient_uid = $1 AND notification_type = 'publish.modify_approved' ORDER BY create_time DESC LIMIT 1",
        )
        .bind(owner.uid)
        .fetch_one(&env.pool)
        .await
        .unwrap();
        assert!(
            notif_body.ends_with("作品平台隐藏已解除，当前仍为仅自己可见。"),
            "unexpected notification body: {notif_body}"
        );

        let now_public: DetailResp = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: false,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(!now_public.is_private);
        assert!(!now_public.is_hidden);

        env.api.clear_token();
        assert_is_ok(
            env.api
                .get_query("/song/detail_by_id", &DetailByIdReq { id: song.id })
                .await,
        )
        .await;

        // Public-song moderation unhide flow (`is_private == false` throughout):
        // report -> uphold hide -> submit modification -> approve -> restores public visibility
        // and sends the `"作品已恢复显示。"` notification branch.
        env.api.set_token(reporter.token.access_token.clone());
        let public_report: ReportSubmitResp = env
            .api
            .post(
                "/report/submit",
                &ReportSubmitReq {
                    target_type: "song".into(),
                    target_id: song.id.0,
                    reason: "other".into(),
                    detail: Some("audio glitch".into()),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        env.api.set_token(contributor.token.access_token.clone());
        let _: ResolveResp = env
            .api
            .post(
                "/report/resolve",
                &ResolveReq {
                    target_type: "song".into(),
                    target_id: song.id.0,
                    verdict: "agree".into(),
                    note: Some("hide while public".into()),
                    content_actions: vec!["hide".into()],
                    author_reason: Some("音频爆音需替换".into()),
                    ignore_reports: false,
                    up_to_report_id: public_report.report_id,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(owner.token.access_token.clone());
        let public_fix: ModifyResp = env
            .api
            .post(
                "/publish/modify",
                &ModifyReq {
                    song_id: song.id,
                    song_temp_id: None,
                    cover_temp_id: None,
                    title: template.title.clone(),
                    subtitle: "Restored Public Audio".into(),
                    description: template.description.clone(),
                    lyrics: template.lyrics.clone(),
                    tag_ids: template.tag_ids.clone(),
                    creation_info: template.creation_info.clone(),
                    production_crew: template.production_crew.clone(),
                    external_links: template.external_links.clone(),
                    explicit: false,
                    comment: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post(
                    "/publish/review/approve",
                    &ApproveReviewReq {
                        review_id: public_fix.review_id,
                        comment: None,
                    },
                )
                .await,
        )
        .await;

        let restored_notif_body: String = sqlx::query_scalar(
            "SELECT body FROM notifications WHERE recipient_uid = $1 AND notification_type = 'publish.modify_approved' ORDER BY id DESC LIMIT 1",
        )
        .bind(owner.uid)
        .fetch_one(&env.pool)
        .await
        .unwrap();
        assert!(
            restored_notif_body.ends_with("作品已恢复显示。"),
            "unexpected restored public notification body: {restored_notif_body}"
        );

        env.api.clear_token();
        let public_again: DetailResp = env
            .api
            .get_query("/song/detail_by_id", &DetailByIdReq { id: song.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(!public_again.is_hidden);
        assert!(!public_again.is_private);
        assert_eq!(public_again.subtitle, "Restored Public Audio");
    })
    .await;
}

#[tokio::test]
async fn test_legacy_redis_cache_without_is_private_falls_back_to_db() {
    use hachimi_world_server::service::song as song_service;
    use hachimi_world_server::web::routes::song::{DetailByIdReq, SetPrivateReq};
    use redis::AsyncCommands;

    with_test_environment(|mut env| async move {
        let (owner, _contributor, song) = setup_song(&mut env).await;

        // Warm cache, then strip `"is_private"` to simulate a pre-261222 Redis payload on rolling deploy.
        let baseline: DetailResp = env
            .api
            .get_query("/song/detail_by_id", &DetailByIdReq { id: song.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        let mut legacy_val = serde_json::to_value(&baseline).unwrap();
        legacy_val
            .as_object_mut()
            .unwrap()
            .remove("is_private")
            .expect("baseline JSON must contain is_private");
        let legacy_json = serde_json::to_string(&legacy_val).unwrap();
        assert!(
            serde_json::from_str::<DetailResp>(&legacy_json).is_err(),
            "without #[serde(default)], legacy payload missing is_private must fail deserialization"
        );

        let key_id = format!("song:detail:{}", song.id);
        let key_jmid = format!("song:detail:{}", song.jmid);

        // 1. `get_detail_with_cache` (via `/song/detail_by_id`) falls back to DB and heals Redis.
        let _: () = env.redis.set(&key_id, &legacy_json).await.unwrap();
        let fetched: DetailResp = env
            .api
            .get_query("/song/detail_by_id", &DetailByIdReq { id: song.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(fetched.id, song.id);
        assert!(!fetched.is_private);
        let healed_raw: String = env.redis.get(&key_id).await.unwrap();
        let healed_parsed: DetailResp =
            serde_json::from_str(&healed_raw).expect("healed Redis entry must parse cleanly");
        assert!(!healed_parsed.is_private);

        // 2. `get_public_detail_with_cache_legacy` also falls back to DB and heals Redis.
        let _: () = env.redis.set(&key_id, &legacy_json).await.unwrap();
        let legacy_batch = song_service::get_public_detail_with_cache_legacy(
            env.redis.clone(),
            &env.pool,
            &[song.id],
        )
        .await
        .unwrap();
        assert_eq!(legacy_batch.len(), 1);
        assert_eq!(legacy_batch[0].as_ref().map(|s| s.id), Some(song.id));
        let healed_legacy_raw: String = env.redis.get(&key_id).await.unwrap();
        assert!(serde_json::from_str::<DetailResp>(&healed_legacy_raw).is_ok());

        // 3. If the song is private in DB and Redis holds a stale/corrupt payload without `is_private`,
        // fallback reads DB truth (`is_private = true`), heals cache, and public readers NEVER leak it.
        env.api.set_token(owner.token.access_token.clone());
        let _: DetailResp = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: true,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        let _: () = env.redis.set(&key_id, &legacy_json).await.unwrap();
        let _: () = env.redis.set(&key_jmid, &legacy_json).await.unwrap();

        let public_map =
            song_service::get_public_detail_with_cache(env.redis.clone(), &env.pool, &[song.id])
                .await
                .unwrap();
        assert!(public_map.is_empty(), "private song must never leak on cache fallback");

        let public_legacy = song_service::get_public_detail_with_cache_legacy(
            env.redis.clone(),
            &env.pool,
            &[song.id],
        )
        .await
        .unwrap();
        assert_eq!(public_legacy.len(), 1);
        assert!(public_legacy[0].is_none(), "legacy public reader must omit private song");

        let healed_private_raw: String = env.redis.get(&key_id).await.unwrap();
        let healed_private: DetailResp = serde_json::from_str(&healed_private_raw).unwrap();
        assert!(healed_private.is_private);

        // 4. Direct cache-hit, `"null"` sentinel, non-existent ID miss, and display_id public reader contracts:
        let empty_legacy =
            song_service::get_public_detail_with_cache_legacy(env.redis.clone(), &env.pool, &[])
                .await
                .unwrap();
        assert!(empty_legacy.is_empty());

        // Warm cache HIT while private -> `get_public_detail_with_cache_legacy` & `by_display_id` return `None`.
        let warm_private_legacy = song_service::get_public_detail_with_cache_legacy(
            env.redis.clone(),
            &env.pool,
            &[song.id],
        )
        .await
        .unwrap();
        assert!(matches!(warm_private_legacy.as_slice(), [None]));
        assert!(
            song_service::get_public_detail_with_cache_by_display_id(
                env.redis.clone(),
                &env.pool,
                &song.jmid,
            )
            .await
            .unwrap()
            .is_none()
        );

        // Non-existent song ID miss writes `"null"` sentinel, and subsequent read hits `"null"` sentinel cleanly.
        let missing_id = SongId(999_999);
        let missing_key = format!("song:detail:{missing_id}");
        let _: () = env.redis.del(&missing_key).await.unwrap();
        let first_miss = song_service::get_public_detail_with_cache_legacy(
            env.redis.clone(),
            &env.pool,
            &[missing_id],
        )
        .await
        .unwrap();
        assert!(matches!(first_miss.as_slice(), [None]));
        let sentinel: String = env.redis.get(&missing_key).await.unwrap();
        assert_eq!(sentinel, "null");
        let second_hit_null = song_service::get_public_detail_with_cache_legacy(
            env.redis.clone(),
            &env.pool,
            &[missing_id],
        )
        .await
        .unwrap();
        assert!(matches!(second_hit_null.as_slice(), [None]));

        // Idempotent `set_private(true)` when already private + `not_found` on unknown song ID:
        env.api.set_token(owner.token.access_token.clone());
        let idempotent_priv: DetailResp = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: true,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(idempotent_priv.is_private);

        let missing_err = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: missing_id,
                    is_private: true,
                },
            )
            .await
            .parse_resp::<DetailResp>()
            .await
            .unwrap_err();
        assert_eq!(missing_err.code, "not_found");

        // Restore public and verify warm cache HIT on `get_public_detail_with_cache_legacy` & `by_display_id`.
        let restored_pub: DetailResp = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: false,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(!restored_pub.is_private);

        // Prime cache via `by_display_id` after injecting legacy JSON on `key_jmid`, then verify warm hits.
        let _: () = env.redis.set(&key_jmid, &legacy_json).await.unwrap();
        let by_jmid = song_service::get_public_detail_with_cache_by_display_id(
            env.redis.clone(),
            &env.pool,
            &song.jmid,
        )
        .await
        .unwrap();
        assert_eq!(by_jmid.as_ref().map(|s| s.id), Some(song.id));

        let warm_pub_legacy = song_service::get_public_detail_with_cache_legacy(
            env.redis.clone(),
            &env.pool,
            &[song.id],
        )
        .await
        .unwrap();
        assert_eq!(warm_pub_legacy.len(), 1);
        assert_eq!(warm_pub_legacy[0].as_ref().map(|s| s.id), Some(song.id));

        // Verify centralized `service::song` public & viewer-scoped read gateways on public vs private songs.
        let future_cutoff = chrono::Utc::now() + chrono::Duration::minutes(5);
        assert!(song_service::get_public_by_id(&env.pool, song.id).await.unwrap().is_some());
        assert_eq!(song_service::list_public_by_ids(&env.pool, &[song.id]).await.unwrap().len(), 1);
        assert!(song_service::list_all_public(&env.pool).await.unwrap().iter().any(|s| s.id == song.id));
        assert!(
            song_service::list_public_by_create_time_before(&env.pool, future_cutoff, 20)
                .await
                .unwrap()
                .iter()
                .any(|s| s.id == song.id)
        );
        assert!(song_service::get_visible_by_id(&env.pool, song.id, None).await.unwrap().is_some());
        assert!(song_service::can_viewer_interact(env.redis.clone(), &env.pool, song.id, None).await.unwrap());

        let _: DetailResp = env
            .api
            .post(
                "/song/set_private",
                &SetPrivateReq {
                    song_id: song.id,
                    is_private: true,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(song_service::get_public_by_id(&env.pool, song.id).await.unwrap().is_none());
        assert!(song_service::list_public_by_ids(&env.pool, &[song.id]).await.unwrap().is_empty());
        assert!(song_service::list_all_public(&env.pool).await.unwrap().iter().all(|s| s.id != song.id));
        assert!(
            song_service::list_public_by_create_time_before(&env.pool, future_cutoff, 20)
                .await
                .unwrap()
                .iter()
                .all(|s| s.id != song.id)
        );
        assert!(song_service::get_visible_by_id(&env.pool, song.id, None).await.unwrap().is_none());
        assert!(
            song_service::get_visible_by_id(&env.pool, song.id, Some(owner.uid))
                .await
                .unwrap()
                .is_some()
        );
        assert!(!song_service::can_viewer_interact(env.redis.clone(), &env.pool, song.id, None).await.unwrap());
        assert!(
            song_service::can_viewer_interact(env.redis.clone(), &env.pool, song.id, Some(owner.uid))
                .await
                .unwrap()
        );
    })
    .await;
}
