mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user, TestUser};
use crate::common::publish::create_approved_song;
use crate::common::typesafe::{get_recovered_typesafe_client, new_content_checker};
use crate::common::{with_test_environment, with_test_environment_with, CommonParse, TestEnvironment, TestOptions};
use chrono::{Duration, Utc};
use hachimi_world_server::db::comment::CommentId;
use hachimi_world_server::db::song::SongId;
use hachimi_world_server::db::user::UserId;
use hachimi_world_server::service::comment::CommentItem;
use hachimi_world_server::service::content_review;
use hachimi_world_server::service::mention::{MentionInput, MentionSourceView};
use hachimi_world_server::service::moment::MomentItem;
use hachimi_world_server::util::redlock::RedLock;
use hachimi_world_server::web::routes::comment::{CommentIdReq, CreateReq as CommentCreateReq, CreateResp as CommentCreateResp, ListReq as CommentListReq, ListResp as CommentListResp};
use hachimi_world_server::web::routes::message::{MarkReadReq, MarkReadResp, ReceivedMentionsReq, ReceivedMentionsResp, SummaryResp};
use hachimi_world_server::web::routes::moment::{CreateReq as MomentCreateReq, CreateResp as MomentCreateResp, MomentIdReq};
use hachimi_world_server::web::routes::report::{ResolveReq, ResolveResp, SubmitReq, SubmitResp};
use hachimi_world_server::web::routes::user::UpdateProfileReq;

const CHECKS_ON: TestOptions = TestOptions { content_check: true, origin_override: None, vrc_cfg: None };

fn login(env: &mut TestEnvironment, user: &TestUser) {
    env.api.set_token(user.token.access_token.clone());
}

async fn wait_lock() {
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
}

fn utf16_len(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

/// Builds a [MentionInput] for `@username` occurring at `prefix`'s end in `content`.
fn span_after(prefix: &str, uid: UserId, username: &str) -> MentionInput {
    MentionInput {
        uid,
        offset: utf16_len(prefix),
        length: 1 + utf16_len(username),
    }
}

async fn new_song(env: &mut TestEnvironment, contributor: &TestUser) -> (SongId, TestUser) {
    let owner = with_new_random_test_user(env).await;
    let song = create_approved_song(env, &owner.token.access_token, &contributor.token.access_token, "Mentioned").await;
    (song.id, owner)
}

async fn new_post(env: &mut TestEnvironment, contributor: &TestUser) -> i64 {
    login(env, contributor);
    let resp: hachimi_world_server::web::routes::post::CreateResp = env.api.post("/post/create", &hachimi_world_server::web::routes::post::CreateReq {
        title: "活动公告".into(),
        content: "正文".into(),
        content_type: "markdown".into(),
        cover_file_id: None,
    }).await.parse_resp().await.unwrap();
    resp.id
}

async fn create_comment(
    env: &TestEnvironment,
    target_type: &str,
    target_id: i64,
    content: &str,
    reply_to_id: Option<CommentId>,
    mentions: Vec<MentionInput>,
) -> Result<Option<CommentItem>, String> {
    env.api.post("/comment/create", &CommentCreateReq {
        target_type: target_type.into(),
        target_id,
        content: content.into(),
        reply_to_id,
        mentions,
    }).await.parse_resp::<CommentCreateResp>().await.map(|x| x.comment).map_err(|e| e.code)
}

async fn create_moment(
    env: &TestEnvironment,
    content: &str,
    mentions: Vec<MentionInput>,
) -> Result<Option<MomentItem>, String> {
    env.api.post("/moment/create", &MomentCreateReq {
        content: content.into(),
        image_ids: vec![],
        attachments: vec![],
        mentions,
    }).await.parse_resp::<MomentCreateResp>().await.map(|x| x.moment).map_err(|e| e.code)
}

async fn summary(env: &TestEnvironment) -> SummaryResp {
    env.api.get("/message/summary").await.parse_resp().await.unwrap()
}

async fn mark_mention_read(env: &TestEnvironment) -> MarkReadResp {
    env.api.post("/message/mark_read", &MarkReadReq { channel: "mention".into() }).await.parse_resp().await.unwrap()
}

async fn received_mentions(env: &TestEnvironment, cursor: Option<String>, limit: Option<i64>) -> Result<ReceivedMentionsResp, String> {
    env.api.get_query("/message/received_mentions", &ReceivedMentionsReq { cursor, limit }).await
        .parse_resp().await.map_err(|e| e.code)
}

async fn run_reviews(env: &TestEnvironment, client: hachimi_world_server::util::typesafe::MockTypeSafeClient, now: chrono::DateTime<Utc>) -> usize {
    let checker = new_content_checker(&env.pool, client).await.unwrap();
    let red_lock = RedLock::new(env.redis.clone()).unwrap();
    content_review::run(&env.pool, &red_lock, Some(&checker), env.file_host.as_ref(), now).await.unwrap()
}

async fn hide_via_report(env: &mut TestEnvironment, reporter: &TestUser, resolver: &TestUser, target_type: &str, target_id: i64) {
    login(env, reporter);
    let report: SubmitResp = env.api.post("/report/submit", &SubmitReq {
        target_type: target_type.into(),
        target_id,
        reason: "spam".into(),
        detail: None,
    }).await.parse_resp().await.unwrap();
    wait_lock().await;
    login(env, resolver);
    let _: ResolveResp = env.api.post("/report/resolve", &ResolveReq {
        target_type: target_type.into(),
        target_id,
        up_to_report_id: report.report_id,
        verdict: "agree".into(),
        content_actions: vec!["hide".into()],
        author_reason: Some("违规内容".into()),
        ignore_reports: false,
        note: None,
    }).await.parse_resp().await.unwrap();
    wait_lock().await;
}

async fn restore_via_report(env: &mut TestEnvironment, resolver: &TestUser, target_type: &str, target_id: i64) {
    login(env, resolver);
    let _: ResolveResp = env.api.post("/report/resolve", &ResolveReq {
        target_type: target_type.into(),
        target_id,
        up_to_report_id: 0,
        verdict: "disagree".into(),
        content_actions: vec!["restore".into()],
        author_reason: None,
        ignore_reports: false,
        note: None,
    }).await.parse_resp().await.unwrap();
    wait_lock().await;
}

#[tokio::test]
async fn mentions_in_comments_moments_and_posts_with_utf16_rename_and_paging() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let (song_id, _owner) = new_song(&mut env, &contributor).await;
        let post_id = new_post(&mut env, &contributor).await;
        let alice = with_new_random_test_user(&mut env).await;
        let bob = with_new_random_test_user(&mut env).await;

        // Give bob a username with an internal space + emoji to test UTF-16 alignment
        login(&mut env, &bob);
        let bob_name = "Hachimi 🔥 Bob";
        env.api.post("/user/update_profile", &UpdateProfileReq {
            username: bob_name.into(),
            bio: None,
            gender: None,
        }).await.parse_resp::<()>().await.unwrap();

        // 1. Alice mentions Bob in a song comment with leading emoji
        login(&mut env, &alice);
        let prefix = "🎵 ";
        let text = format!("{prefix}@{bob_name} 快听这首");
        let comment = create_comment(
            &env, "song", song_id.0, &text, None,
            vec![span_after(prefix, bob.uid, bob_name)],
        ).await.unwrap().unwrap();
        assert_eq!(comment.mentions.len(), 1);
        assert_eq!(comment.mentions[0].uid, bob.uid);
        assert_eq!(comment.mentions[0].offset, 3); // '🎵'(2) + ' '(1)
        assert_eq!(comment.mentions[0].length, 1 + utf16_len(bob_name));
        assert_eq!(comment.mentions[0].username, bob_name);

        // 2. Alice mentions Bob in a post comment
        wait_lock().await;
        let post_text = format!("@{bob_name} 看公告");
        let post_comment = create_comment(
            &env, "post", post_id, &post_text, None,
            vec![span_after("", bob.uid, bob_name)],
        ).await.unwrap().unwrap();
        assert_eq!(post_comment.mentions.len(), 1);

        // 3. Alice mentions Bob in a moment
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let moment_text = format!("分享给 @{bob_name}");
        let moment = create_moment(
            &env, &moment_text,
            vec![span_after("分享给 ", bob.uid, bob_name)],
        ).await.unwrap().unwrap();
        assert_eq!(moment.mentions.len(), 1);
        assert_eq!(moment.mentions[0].uid, bob.uid);

        // 4. Bob renames himself; original content snapshot + offsets stay valid while username refreshes
        login(&mut env, &bob);
        let bob_new_name = "BobRenamed";
        env.api.post("/user/update_profile", &UpdateProfileReq {
            username: bob_new_name.into(),
            bio: None,
            gender: None,
        }).await.parse_resp::<()>().await.unwrap();

        let listed: CommentListResp = env.api.get_query("/comment/list", &CommentListReq {
            target_type: "song".into(), target_id: song_id.0, order: None, after_time: None, after_comment_id: None, limit: None,
        }).await.parse_resp().await.unwrap();
        assert_eq!(listed.threads[0].comment.content, text);
        assert_eq!(listed.threads[0].comment.mentions[0].uid, bob.uid);
        assert_eq!(listed.threads[0].comment.mentions[0].username, bob_new_name);

        // 5. Bob's summary & inbox pagination across mixed sources (newest first: moment -> post comment -> song comment)
        let s = summary(&env).await;
        assert_eq!(s.mention_unread, 3);
        assert_eq!(s.total_unread, 3);

        let p1 = received_mentions(&env, None, Some(2)).await.unwrap();
        assert_eq!(p1.items.len(), 2);
        assert!(p1.next_cursor.is_some());
        assert!(matches!(&p1.items[0].source, MentionSourceView::Moment(m) if m.moment_id == moment.id));
        assert!(matches!(&p1.items[1].source, MentionSourceView::Comment(c) if c.comment.id == post_comment.id && c.target.target_type == "post"));

        let p2 = received_mentions(&env, p1.next_cursor, Some(2)).await.unwrap();
        assert_eq!(p2.items.len(), 1);
        assert!(p2.next_cursor.is_none());
        assert!(matches!(&p2.items[0].source, MentionSourceView::Comment(c) if c.comment.id == comment.id && c.target.target_type == "song"));

        // Invalid cursor fails cleanly
        assert_eq!(received_mentions(&env, Some("bad".into()), None).await.unwrap_err(), "invalid_cursor");

        // Marking mention channel read zeroes unread count without clearing the list
        let marked = mark_mention_read(&env).await;
        let s2 = summary(&env).await;
        assert_eq!(s2.mention_unread, 0);
        assert_eq!(s2.mention_read_time, marked.read_time);
        assert_eq!(received_mentions(&env, None, None).await.unwrap().items.len(), 3);
    }).await
}

#[tokio::test]
async fn dedup_self_and_reply_target_and_validation() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let (song_id, owner) = new_song(&mut env, &contributor).await;
        let alice = with_new_random_test_user(&mut env).await;
        let bob = with_new_random_test_user(&mut env).await;

        // 1. Self-mention + duplicate mention of Bob + mentioning owner on top-level song comment
        login(&mut env, &alice);
        let p0 = "";
        let s1 = format!("@{} ", alice.name);
        let s2 = format!("@{} ", bob.name);
        let s3 = format!("@{} ", bob.name);
        let s4 = format!("@{}", owner.name);
        let content = format!("{s1}{s2}{s3}{s4}");
        let m_self = span_after(p0, alice.uid, &alice.name);
        let m_bob1 = span_after(&s1, bob.uid, &bob.name);
        let m_bob2 = span_after(&format!("{s1}{s2}"), bob.uid, &bob.name);
        let m_owner = span_after(&format!("{s1}{s2}{s3}"), owner.uid, &owner.name);

        let comment = create_comment(&env, "song", song_id.0, &content, None, vec![m_self, m_bob1, m_bob2, m_owner]).await.unwrap().unwrap();
        // All 4 inline spans are preserved for rendering
        assert_eq!(comment.mentions.len(), 4);

        // Alice self-mention -> 0 unread
        assert_eq!(summary(&env).await.mention_unread, 0);
        // Bob mentioned twice -> 1 unread
        login(&mut env, &bob);
        assert_eq!(summary(&env).await.mention_unread, 1);
        // Song owner already got reply notification for top-level comment -> reply_unread = 1, mention_unread = 0
        login(&mut env, &owner);
        let s_owner = summary(&env).await;
        assert_eq!(s_owner.reply_unread, 1);
        assert_eq!(s_owner.mention_unread, 0);

        // 2. Bob replies to Alice's comment while mentioning both Alice (reply_to_uid) and Owner (not reply_to_uid)
        login(&mut env, &bob);
        let r1 = format!("@{} ", alice.name);
        let r_content = format!("{r1}@{}", owner.name);
        let reply = create_comment(
            &env, "song", song_id.0, &r_content, Some(comment.id),
            vec![span_after("", alice.uid, &alice.name), span_after(&r1, owner.uid, &owner.name)],
        ).await.unwrap().unwrap();
        assert_eq!(reply.mentions.len(), 2);

        // Alice only gets reply notification, NOT mention notification
        login(&mut env, &alice);
        let s_alice = summary(&env).await;
        assert_eq!(s_alice.reply_unread, 1);
        assert_eq!(s_alice.mention_unread, 0);
        // Owner was NOT reply_to_uid here, so Owner DOES get the mention notification!
        login(&mut env, &owner);
        assert_eq!(summary(&env).await.mention_unread, 1);

        // 3. Spoofed uid (text says @bob, uid is alice) is silently dropped; post succeeds as plain text
        login(&mut env, &alice);
        wait_lock().await;
        let spoof_text = format!("@{}", bob.name);
        let spoof = create_comment(
            &env, "song", song_id.0, &spoof_text, None,
            vec![span_after("", alice.uid, &bob.name)],
        ).await.unwrap().unwrap();
        assert!(spoof.mentions.is_empty());

        // 4. Invalid spans (overlapping / split surrogate / out of bounds) -> invalid_mentions
        assert_eq!(
            create_comment(&env, "song", song_id.0, "🎵 @x", None, vec![MentionInput { uid: bob.uid, offset: 1, length: 2 }]).await.unwrap_err(),
            "invalid_mentions",
        );
        assert_eq!(
            create_comment(&env, "song", song_id.0, &format!("@{}", bob.name), None, vec![
                MentionInput { uid: bob.uid, offset: 0, length: 2 },
                MentionInput { uid: alice.uid, offset: 1, length: 2 },
            ]).await.unwrap_err(),
            "invalid_mentions",
        );

        // 5. Too many distinct users in comment (> 5) -> too_many_mentions
        let mut users = vec![];
        for _ in 0..6 {
            users.push(with_new_random_test_user(&mut env).await);
        }
        login(&mut env, &alice);
        let mut text_6 = String::new();
        let mut spans_6 = vec![];
        for u in &users {
            spans_6.push(span_after(&text_6, u.uid, &u.name));
            text_6.push('@');
            text_6.push_str(&u.name);
            text_6.push(' ');
        }
        let text_6 = text_6.trim_end();
        assert_eq!(
            create_comment(&env, "song", song_id.0, text_6, None, spans_6).await.unwrap_err(),
            "too_many_mentions",
        );
    }).await
}

#[tokio::test]
async fn delayed_content_review_and_visibility_lifecycle() {
    with_test_environment_with(CHECKS_ON, |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let (song_id, _owner) = new_song(&mut env, &contributor).await;
        let alice = with_new_random_test_user(&mut env).await;
        let bob = with_new_random_test_user(&mut env).await;
        let reporter = with_new_random_test_user(&mut env).await;

        // 1. Failing Jev puts comment & moment into content_review; Bob gets NO mention yet
        login(&mut env, &alice);
        let c_text = format!("#down @{}", bob.name);
        let pending_c = create_comment(&env, "song", song_id.0, &c_text, None, vec![span_after("#down ", bob.uid, &bob.name)]).await.unwrap();
        assert!(pending_c.is_none());

        let m_text = format!("#down @{}", bob.name);
        let pending_m = create_moment(&env, &m_text, vec![span_after("#down ", bob.uid, &bob.name)]).await.unwrap();
        assert!(pending_m.is_none());

        login(&mut env, &bob);
        assert_eq!(summary(&env).await.mention_unread, 0);
        assert!(received_mentions(&env, None, None).await.unwrap().items.is_empty());

        // 2. Once Jev recovers and review runs, both publish and appear in Bob's mention inbox
        run_reviews(&env, get_recovered_typesafe_client(), Utc::now() + Duration::minutes(2)).await;
        assert_eq!(summary(&env).await.mention_unread, 2);
        let page = received_mentions(&env, None, None).await.unwrap();
        assert_eq!(page.items.len(), 2);

        let (comment_id, moment_id) = match (&page.items[0].source, &page.items[1].source) {
            (MentionSourceView::Moment(m), MentionSourceView::Comment(c)) => (c.comment.id, m.moment_id),
            (MentionSourceView::Comment(c), MentionSourceView::Moment(m)) => (c.comment.id, m.moment_id),
            _ => panic!("expected one comment and one moment mention"),
        };

        // 3. Hiding the moment via report removes it from Bob's unread & inbox; restoring brings it back
        hide_via_report(&mut env, &reporter, &contributor, "moment", moment_id.0).await;
        login(&mut env, &bob);
        assert_eq!(summary(&env).await.mention_unread, 1);
        assert_eq!(received_mentions(&env, None, None).await.unwrap().items.len(), 1);

        restore_via_report(&mut env, &contributor, "moment", moment_id.0).await;
        login(&mut env, &bob);
        assert_eq!(summary(&env).await.mention_unread, 2);
        assert_eq!(received_mentions(&env, None, None).await.unwrap().items.len(), 2);

        // 4. Author deleting comment and moment hides them from Bob's unread & inbox
        login(&mut env, &alice);
        env.api.post("/comment/delete", &CommentIdReq { comment_id }).await.parse_resp::<()>().await.unwrap();
        env.api.post("/moment/delete", &MomentIdReq { moment_id }).await.parse_resp::<()>().await.unwrap();

        login(&mut env, &bob);
        assert_eq!(summary(&env).await.mention_unread, 0);
        assert!(received_mentions(&env, None, None).await.unwrap().items.is_empty());

        // 5. Blocked review is never published and never mentions Bob
        login(&mut env, &alice);
        wait_lock().await;
        let blocked_c = create_comment(&env, "song", song_id.0, &format!("#sexual @{}", bob.name), None, vec![span_after("#sexual ", bob.uid, &bob.name)]).await;
        assert_eq!(blocked_c.unwrap_err(), "comment_rejected");
    }).await
}
