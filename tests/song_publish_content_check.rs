mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::{create_approved_song, publish_template, read_test_mp3};
use crate::common::typesafe::{get_mock_typesafe_client, new_content_checker};
use crate::common::{
    assert_is_ok, with_test_environment_with, ApiClient, CommonParse, TestEnvironment, TestOptions,
};
use chrono::Utc;
use hachimi_world_server::db::email_outbox::EmailOutbox;
use hachimi_world_server::db::song::{ISongDao, SongDao, SongId};
use hachimi_world_server::db::song_publishing_review::{
    self, PublishContentCheckStatus, ReviewCheckData, SongPublishingReview,
    SongPublishingReviewDao, SongReviewCheckField,
};
use hachimi_world_server::db::song_publishing_review_history::{
    self, ISongPublishingReviewHistoryDao, SongPublishingReviewHistoryDao,
};
use hachimi_world_server::db::CrudDao;
use hachimi_world_server::service::publish::{self, ApprovalActor, ApproveOutcome};
use hachimi_world_server::service::song::{CreationTypeInfo, ExternalLink};
use hachimi_world_server::service::song_publish_check;
use hachimi_world_server::util::typesafe::MockTypeSafeClient;
use hachimi_world_server::web::routes::notification::{
    ListReq as NotificationListReq, ListResp as NotificationListResp, NotificationItem,
};
use hachimi_world_server::web::routes::publish::review::{
    ApproveReviewReq, DetailReq as ReviewDetailReq, DetailResp as ReviewDetailResp,
    ReviewHistoryListReq, ReviewHistoryListResp, ReviewModifyReq,
};
use hachimi_world_server::web::routes::publish::{
    CreationInfo, ModifyReq, ModifyResp, PageReq, PageResp, ProductionItem, PublishResp,
    UploadAudioFileResp, UploadImageResp,
};
use hachimi_world_server::web::routes::report::{ResolveReq, SubmitReq, SubmitResp};
use hachimi_world_server::web::routes::song::{
    DetailReq as SongDetailReq, DetailResp as SongDetailResp, TagCreateReq, TagCreateResp,
};
use hachimi_world_server::web::routes::user::UpdateProfileReq;
use image::{ImageFormat, Rgb, RgbImage};
use reqwest::multipart::{Form, Part};
use serde_json::Value;
use std::sync::Arc;

const CHECKS_ON: TestOptions = TestOptions { content_check: true, origin_override: None, vrc_cfg: None };
const GREY: [u8; 3] = [128, 128, 128];
const RED: [u8; 3] = [230, 20, 20];
const PAGE_20: PageReq = PageReq { page_index: 0, page_size: 20 };

fn png(color: [u8; 3]) -> Vec<u8> {
    let mut bytes = Vec::new();
    RgbImage::from_pixel(300, 200, Rgb(color))
        .write_to(&mut std::io::Cursor::new(&mut bytes), ImageFormat::Png)
        .unwrap();
    bytes
}

async fn upload_cover(api: &ApiClient, color: [u8; 3]) -> String {
    api.post_raw("/publish/upload_cover_image")
        .multipart(Form::new().part("file", Part::bytes(png(color)).file_name("cover.png")))
        .send().await.unwrap()
        .parse_resp::<UploadImageResp>().await.unwrap()
        .temp_id
}

async fn upload_audio(api: &ApiClient) -> String {
    api.post_raw("/publish/upload_audio_file")
        .multipart(Form::new().part("file", Part::bytes(read_test_mp3()).file_name("song.mp3")))
        .send().await.unwrap()
        .parse_resp::<UploadAudioFileResp>().await.unwrap()
        .temp_id
}

async fn create_tag(api: &ApiClient, name: &str, description: Option<&str>) -> i64 {
    api.post("/song/tag/create", &TagCreateReq { name: name.into(), description: description.map(str::to_string) })
        .await.parse_resp::<TagCreateResp>().await.unwrap().id
}

async fn run_worker(env: &TestEnvironment, client: MockTypeSafeClient, now: chrono::DateTime<Utc>) -> usize {
    let mut state = env.app_state.clone();
    state.content_checker = Some(Arc::new(new_content_checker(&env.pool, client).await.unwrap()));
    song_publish_check::run(&state, now).await.unwrap()
}

async fn run_worker_disabled(env: &TestEnvironment, now: chrono::DateTime<Utc>) -> usize {
    let mut state = env.app_state.clone();
    state.content_checker = None;
    song_publish_check::run(&state, now).await.unwrap()
}

async fn wait_lock() {
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
}

async fn submit_modify(api: &ApiClient, req: &ModifyReq) -> i64 {
    api.post("/publish/modify", req).await.parse_resp::<ModifyResp>().await.unwrap().review_id
}

async fn get_review(env: &TestEnvironment, review_id: i64) -> SongPublishingReview {
    SongPublishingReviewDao::get_by_id(&env.pool, review_id).await.unwrap().unwrap()
}

async fn review_page(api: &ApiClient, path: &str) -> PageResp {
    api.get_query(path, &PAGE_20).await.parse_resp().await.unwrap()
}

async fn review_detail(api: &ApiClient, review_id: i64) -> ReviewDetailResp {
    api.get_query("/publish/review/detail", &ReviewDetailReq { review_id }).await.parse_resp().await.unwrap()
}

async fn notifications(api: &ApiClient) -> Vec<NotificationItem> {
    api.get_query("/notification/list", &NotificationListReq { before_id: None, limit: None })
        .await.parse_resp::<NotificationListResp>().await.unwrap().items
}

async fn outbox_emails(env: &TestEnvironment) -> Vec<EmailOutbox> {
    sqlx::query_as::<_, EmailOutbox>("SELECT * FROM email_outbox ORDER BY id")
        .fetch_all(&env.pool).await.unwrap()
}

async fn content_check_subjects_and_targets(env: &TestEnvironment) -> Vec<(String, Option<i64>)> {
    sqlx::query_as("SELECT subject, target_id FROM content_checks ORDER BY id")
        .fetch_all(&env.pool).await.unwrap()
}

fn empty_creation_info() -> CreationInfo {
    CreationInfo { creation_type: 0, origin_info: None, origin_infos: None, derivative_info: None }
}

fn base_modify_req(song_id: SongId, title: &str, lyrics: &str) -> ModifyReq {
    ModifyReq {
        song_id,
        song_temp_id: None,
        cover_temp_id: None,
        title: title.into(),
        subtitle: "Sub".into(),
        description: "Desc".into(),
        lyrics: lyrics.into(),
        tag_ids: vec![],
        creation_info: empty_creation_info(),
        production_crew: vec![],
        external_links: vec![],
        explicit: false,
        comment: None,
    }
}

fn base_review_modify_req(review_id: i64, title: &str, lyrics: &str, creation_info: CreationInfo) -> ReviewModifyReq {
    ReviewModifyReq {
        review_id,
        song_temp_id: None,
        cover_temp_id: None,
        title: title.into(),
        subtitle: "Sub".into(),
        description: "Desc".into(),
        lyrics: lyrics.into(),
        tag_ids: vec![],
        creation_info,
        production_crew: vec![],
        external_links: vec![],
        explicit: false,
        comment: None,
    }
}

#[tokio::test]
async fn create_song_passes_checks_stays_pending_and_backfills_target_id() {
    with_test_environment_with(CHECKS_ON, |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let _uploader = with_new_random_test_user(&mut env).await;
        let tag_id = create_tag(&env.api, "鬼畜调教", Some("好听")).await;

        let mut req = publish_template(&env).await;
        req.cover_temp_id = upload_cover(&env.api, GREY).await;
        req.title = "正常标题".into();
        req.lyrics = "哈基米南北绿豆".into();
        req.tag_ids = vec![tag_id];
        req.jmid = Some("JM-TEST-101".into());

        let published: PublishResp = env.api.post("/publish/publish", &req).await.parse_resp().await.unwrap();
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);

        // TYPE_CREATE stays pending even when all 3 checks pass
        let review = get_review(&env, published.review_id).await;
        assert_eq!(review.status, song_publishing_review::STATUS_PENDING);
        assert_eq!(review.parsed_check_status(), Some(PublishContentCheckStatus::Passed));
        assert_eq!(review.parsed_check_data().content_check_ids.len(), 3);

        // Author never sees content_check; contributor sees passed summary & detail
        assert!(review_page(&env.api, "/publish/review/page").await.data[0].content_check.is_none());
        assert!(review_detail(&env.api, published.review_id).await.content_check.is_none());

        env.api.set_token(contributor.token.access_token.clone());
        assert_eq!(
            review_page(&env.api, "/publish/review/page_contributor").await.data[0].content_check.as_ref().unwrap().status,
            PublishContentCheckStatus::Passed
        );
        assert_eq!(
            review_detail(&env.api, published.review_id).await.content_check.unwrap().status,
            PublishContentCheckStatus::Passed
        );

        // Manual approve backfills target_id on all 3 content_checks rows
        assert_is_ok(env.api.post("/publish/review/approve", &ApproveReviewReq {
            review_id: published.review_id,
            comment: Some("LGTM".into()),
        }).await).await;
        let song = SongDao::get_by_display_id(&env.pool, &published.song_display_id).await.unwrap().unwrap();
        let raw_checks = content_check_subjects_and_targets(&env).await;
        assert_eq!(raw_checks.len(), 3);
        assert!(raw_checks.iter().all(|(_, tid)| *tid == Some(song.id.0)));
    })
    .await;
}

#[tokio::test]
async fn modify_without_audio_change_auto_approves_transparently() {
    with_test_environment_with(CHECKS_ON, |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let uploader = with_new_random_test_user(&mut env).await;
        let song = create_approved_song(&mut env, &uploader.token.access_token, &contributor.token.access_token, "AutoSong").await;
        wait_lock().await;

        let mut req = base_modify_req(song.id, "改后标题", "改后正常歌词");
        req.cover_temp_id = Some(upload_cover(&env.api, GREY).await);
        let emails_before = outbox_emails(&env).await.len();
        let review_id = submit_modify(&env.api, &req).await;
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);

        let review = get_review(&env, review_id).await;
        assert_eq!(review.status, song_publishing_review::STATUS_APPROVED);
        assert_eq!(review.parsed_check_status(), Some(PublishContentCheckStatus::Passed));

        let live: SongDetailResp = env.api.get_query("/song/detail", &SongDetailReq { id: song.jmid.clone() })
            .await.parse_resp().await.unwrap();
        assert_eq!(live.title, "改后标题");
        assert_eq!(live.lyrics, "改后正常歌词");

        // External transparency: history, notification, and email match manual approval
        let history_resp: ReviewHistoryListResp = env.api
            .get_query("/publish/review/history/list", &ReviewHistoryListReq { review_id, page_index: 0, page_size: 20 })
            .await.parse_resp().await.unwrap();
        assert_eq!(history_resp.data.len(), 1);
        assert_eq!(history_resp.data[0].action_type, song_publishing_review_history::ACTION_SUBMIT);

        let notifs = notifications(&env.api).await;
        assert_eq!(notifs[0].notification_type, "publish.modify_approved");
        assert!(notifs[0].body.contains("已通过审核并生效") && !notifs[0].body.contains("自动审核"));

        let emails = outbox_emails(&env).await;
        assert_eq!(emails.len(), emails_before + 1);
        assert_eq!(emails.last().unwrap().to_address, uploader.email);
        assert_eq!(emails.last().unwrap().subject, "您的作品编辑请求已通过");
    })
    .await;
}

#[tokio::test]
async fn audio_replace_and_hidden_song_do_not_auto_approve() {
    with_test_environment_with(CHECKS_ON, |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let uploader = with_new_random_test_user(&mut env).await;
        let reporter = with_new_random_test_user(&mut env).await;
        let song = create_approved_song(&mut env, &uploader.token.access_token, &contributor.token.access_token, "GuardSong").await;
        wait_lock().await;

        // 1. Audio replacement stays pending even when checks pass
        let mut audio_req = base_modify_req(song.id, "换音频标题", "正常歌词");
        audio_req.song_temp_id = Some(upload_audio(&env.api).await);
        let audio_rev = submit_modify(&env.api, &audio_req).await;
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        assert_eq!(get_review(&env, audio_rev).await.status, song_publishing_review::STATUS_PENDING);
        assert_eq!(get_review(&env, audio_rev).await.parsed_check_status(), Some(PublishContentCheckStatus::Passed));

        // 2. Hidden song stays pending and remains hidden until contributor approves manually
        env.api.set_token(reporter.token.access_token.clone());
        let report: SubmitResp = env.api.post("/report/submit", &SubmitReq {
            target_type: "song".into(), target_id: song.id.0, reason: "spam".into(), detail: None,
        }).await.parse_resp().await.unwrap();
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(env.api.post("/report/resolve", &ResolveReq {
            target_type: "song".into(), target_id: song.id.0, verdict: "agree".into(),
            note: Some("hide".into()), content_actions: vec!["hide".into()],
            author_reason: Some("违反规范".into()), ignore_reports: false, up_to_report_id: report.report_id,
        }).await).await;

        env.api.set_token(uploader.token.access_token.clone());
        wait_lock().await;
        let hidden_rev = submit_modify(&env.api, &base_modify_req(song.id, "无害改标题", "无害歌词")).await;
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        assert_eq!(get_review(&env, hidden_rev).await.status, song_publishing_review::STATUS_PENDING);
        assert!(SongDao::get_by_id(&env.pool, song.id).await.unwrap().unwrap().is_hidden);

        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(env.api.post("/publish/review/approve", &ApproveReviewReq { review_id: hidden_rev, comment: None }).await).await;
        assert!(!SongDao::get_by_id(&env.pool, song.id).await.unwrap().unwrap().is_hidden);
    })
    .await;
}

#[tokio::test]
async fn flagged_fields_stay_pending_and_reasons_are_hidden_from_authors() {
    with_test_environment_with(CHECKS_ON, |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let uploader = with_new_random_test_user(&mut env).await;
        let crew_user = with_new_random_test_user(&mut env).await;
        env.api.set_token(crew_user.token.access_token.clone());
        env.api.post("/user/update_profile", &UpdateProfileReq {
            username: "BoundUser".into(), bio: None, gender: None,
        }).await.parse_resp::<()>().await.unwrap();
        sqlx::query("UPDATE users SET username = 'Bad#sexual' WHERE id = $1").bind(crew_user.uid).execute(&env.pool).await.unwrap();

        let song = create_approved_song(&mut env, &uploader.token.access_token, &contributor.token.access_token, "FlagTest").await;
        wait_lock().await;

        let mut req = base_modify_req(song.id, "正常标题", "色情歌词 #sexual");
        req.cover_temp_id = Some(upload_cover(&env.api, RED).await);
        req.external_links = vec![ExternalLink { platform: "custom".into(), url: "https://example.com/#spam".into() }];
        req.production_crew = vec![
            ProductionItem { role: "作曲".into(), uid: Some(crew_user.uid), name: None },
            ProductionItem { role: "自由人员".into(), uid: None, name: Some("坏名字 #sexual".into()) },
        ];
        req.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: Some(CreationTypeInfo {
                song_display_id: None, origin_work_id: None, origin_work: None,
                title: Some("坏原曲 #spam".into()), artist: Some("群星".into()), url: None, origin_type: 0,
            }),
            origin_infos: None, derivative_info: None,
        };

        let review_id = submit_modify(&env.api, &req).await;
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        assert_eq!(get_review(&env, review_id).await.status, song_publishing_review::STATUS_PENDING);
        assert_eq!(get_review(&env, review_id).await.parsed_check_status(), Some(PublishContentCheckStatus::Flagged));

        // Author sees NO content_check / flagged_reasons / blocked_by
        let page_raw = env.api.get_query("/publish/review/page", &PAGE_20).await.json::<Value>().await.unwrap().to_string();
        assert!(!page_raw.contains("content_check") && !page_raw.contains("flagged_reasons"));
        let detail_raw = env.api.get_query("/publish/review/detail", &ReviewDetailReq { review_id }).await.json::<Value>().await.unwrap().to_string();
        assert!(!detail_raw.contains("content_check") && !detail_raw.contains("flagged_reasons") && !detail_raw.contains("blocked_by"));

        // Contributor sees all 3 flagged fields (metadata, lyrics, cover) and their policy reasons
        env.api.set_token(contributor.token.access_token.clone());
        let summary = review_page(&env.api, "/publish/review/page_contributor").await.data[0].content_check.clone().unwrap();
        assert_eq!(summary.status, PublishContentCheckStatus::Flagged);
        assert_eq!(summary.flagged_fields, vec![SongReviewCheckField::Metadata, SongReviewCheckField::Lyrics, SongReviewCheckField::Cover]);

        let detail_cc = review_detail(&env.api, review_id).await.content_check.unwrap();
        assert!(detail_cc.flagged_reasons.iter().any(|r| r.field == SongReviewCheckField::Metadata && r.blocked_by.contains(&"spam".to_string())));
        assert!(detail_cc.flagged_reasons.iter().any(|r| r.field == SongReviewCheckField::Lyrics && r.blocked_by == vec!["sexual"]));
        assert!(detail_cc.flagged_reasons.iter().any(|r| r.field == SongReviewCheckField::Cover && r.blocked_by == vec!["sexual"]));

        // Bound crew ignores bound user's username
        env.api.set_token(uploader.token.access_token.clone());
        wait_lock().await;
        let mut bound_only = base_modify_req(song.id, "正常标题2", "正常歌词2");
        bound_only.production_crew = vec![ProductionItem { role: "作曲".into(), uid: Some(crew_user.uid), name: None }];
        let bound_id = submit_modify(&env.api, &bound_only).await;
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        assert_eq!(get_review(&env, bound_id).await.status, song_publishing_review::STATUS_APPROVED);
    })
    .await;
}

#[tokio::test]
async fn jev_errors_and_disabled_checker_stay_pending_for_manual_review() {
    with_test_environment_with(CHECKS_ON, |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let uploader = with_new_random_test_user(&mut env).await;
        let song = create_approved_song(&mut env, &uploader.token.access_token, &contributor.token.access_token, "FailSong").await;
        wait_lock().await;

        let mut req = base_modify_req(song.id, "干净标题", "歌词超时 #down");
        req.cover_temp_id = Some(upload_cover(&env.api, GREY).await);
        let review_id = submit_modify(&env.api, &req).await;

        // Jev failure routes immediately to manual review (`failed`), never auto-approves
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        let r = get_review(&env, review_id).await;
        assert_eq!(r.status, song_publishing_review::STATUS_PENDING);
        assert_eq!(r.parsed_check_status(), Some(PublishContentCheckStatus::Failed));
        assert_eq!(r.parsed_check_data().errored_fields, vec![SongReviewCheckField::Lyrics]);

        // Runtime disable settles pending check as `skipped` without auto-approving
        wait_lock().await;
        let rev2 = submit_modify(&env.api, &base_modify_req(song.id, "关机审标题", "正常歌词")).await;
        assert_eq!(run_worker_disabled(&env, Utc::now()).await, 1);
        let r2 = get_review(&env, rev2).await;
        assert_eq!(r2.parsed_check_status(), Some(PublishContentCheckStatus::Skipped));
        assert_eq!(r2.status, song_publishing_review::STATUS_PENDING);
    })
    .await;
}

#[tokio::test]
async fn external_cover_url_fails_safely_without_ssrf() {
    with_test_environment_with(CHECKS_ON, |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let uploader = with_new_random_test_user(&mut env).await;
        let song = create_approved_song(&mut env, &uploader.token.access_token, &contributor.token.access_token, "SsrfSong").await;
        wait_lock().await;

        let review_id = submit_modify(&env.api, &base_modify_req(song.id, "外链封面测试", "正常歌词")).await;
        let mut review = get_review(&env, review_id).await;
        review.data["song_info"]["cover_art_url"] = serde_json::json!("https://evil.example.com/internal.webp");
        SongPublishingReviewDao::update_by_id(&env.pool, &review).await.unwrap();

        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        let after = get_review(&env, review_id).await;
        assert_eq!(after.status, song_publishing_review::STATUS_PENDING);
        assert_eq!(after.parsed_check_status(), Some(PublishContentCheckStatus::Failed));
        assert_eq!(after.parsed_check_data().errored_fields, vec![SongReviewCheckField::Cover]);
    })
    .await;
}

#[tokio::test]
async fn review_modify_and_duplicate_modify_merge_in_place_and_split_emails() {
    with_test_environment_with(CHECKS_ON, |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let uploader = with_new_random_test_user(&mut env).await;
        let song = create_approved_song(&mut env, &uploader.token.access_token, &contributor.token.access_token, "MergeSong").await;
        wait_lock().await;

        // 1. Duplicate POST /publish/modify merges in place (same review_id, revision=2, history preserved)
        let mut req1 = base_modify_req(song.id, "第一次改稿", "违规歌词 #sexual");
        req1.comment = Some("初次修改".into());
        let mod1 = submit_modify(&env.api, &req1).await;
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        assert_eq!(get_review(&env, mod1).await.parsed_check_status(), Some(PublishContentCheckStatus::Flagged));

        wait_lock().await;
        let mut req2 = base_modify_req(song.id, "第二次改稿", "仍违规 #sexual");
        req2.comment = Some("二次提交".into());
        let mod2 = submit_modify(&env.api, &req2).await;
        assert_eq!(mod2, mod1);
        let merged = get_review(&env, mod1).await;
        assert_eq!(merged.revision, 2);
        assert_eq!(merged.parsed_check_status(), Some(PublishContentCheckStatus::Pending));
        let histories = SongPublishingReviewHistoryDao::page_by_review_id(&env.pool, mod1, 0, 20).await.unwrap();
        assert_eq!(histories.len(), 2);
        assert_eq!(histories[0].action_type, song_publishing_review_history::ACTION_MODIFY);

        // 2. review_modify fixes lyrics -> rev=3, no contributor email noise, stale rev=1 rejected
        let emails_before = outbox_emails(&env).await.len();
        wait_lock().await;
        assert_is_ok(env.api.post("/publish/review/modify", &base_review_modify_req(mod1, "第二次改稿", "修复后的正常歌词", empty_creation_info())).await).await;
        assert_eq!(outbox_emails(&env).await.len(), emails_before);
        assert_eq!(get_review(&env, mod1).await.revision, 3);

        let stale = publish::approve_review(
            &env.app_state,
            mod1,
            ApprovalActor::AutoModeration { expected_revision: 1, check_data: ReviewCheckData::default(), now: Utc::now() },
        ).await.unwrap();
        assert_eq!(stale, ApproveOutcome::AutoApproveSkipped { reason: "revision_mismatch" });

        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        assert_eq!(get_review(&env, mod1).await.status, song_publishing_review::STATUS_APPROVED);
        assert_eq!(SongDao::get_by_id(&env.pool, song.id).await.unwrap().unwrap().lyrics, "修复后的正常歌词");

        // 3. review_modify on audio-replaced modify & TYPE_CREATE MUST email contributors
        wait_lock().await;
        let mut audio_req = base_modify_req(song.id, "音频改稿", "歌词");
        audio_req.song_temp_id = Some(upload_audio(&env.api).await);
        let audio_id = submit_modify(&env.api, &audio_req).await;
        let emails_before_audio = outbox_emails(&env).await.len();
        wait_lock().await;
        assert_is_ok(env.api.post("/publish/review/modify", &base_review_modify_req(audio_id, "音频改稿2", "歌词2", audio_req.creation_info)).await).await;
        assert_eq!(outbox_emails(&env).await.len(), emails_before_audio + 1);

        wait_lock().await;
        let mut create_req = publish_template(&env).await;
        create_req.jmid = None;
        let created: PublishResp = env.api.post("/publish/publish", &create_req).await.parse_resp().await.unwrap();
        let emails_before_create = outbox_emails(&env).await.len();
        wait_lock().await;
        assert_is_ok(env.api.post("/publish/review/modify", &base_review_modify_req(created.review_id, "新歌修改", "歌词", create_req.creation_info)).await).await;
        assert_eq!(outbox_emails(&env).await.len(), emails_before_create + 1);
    })
    .await;
}

#[tokio::test]
async fn lyrics_lrc_stripping_and_over_limit_work_end_to_end() {
    with_test_environment_with(CHECKS_ON, |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let uploader = with_new_random_test_user(&mut env).await;
        let song = create_approved_song(&mut env, &uploader.token.access_token, &contributor.token.access_token, "LyricsRules").await;
        wait_lock().await;

        // 1. Placeholder-only LRC skips song.lyrics and auto-approves
        let r1 = submit_modify(&env.api, &base_modify_req(song.id, "空歌词占位", "[00:00.000]\n[00:05.12]   ")).await;
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        assert_eq!(get_review(&env, r1).await.status, song_publishing_review::STATUS_APPROVED);
        assert!(content_check_subjects_and_targets(&env).await.iter().all(|(s, _)| s != "song.lyrics"));

        // 2. [by: ...] header tag is preserved and caught
        wait_lock().await;
        let r2 = submit_modify(&env.api, &base_modify_req(song.id, "空歌词占位", "[by: 加微信 #spam]\n[00:01.00]正常一句")).await;
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        let rev2 = get_review(&env, r2).await;
        assert_eq!(rev2.parsed_check_status(), Some(PublishContentCheckStatus::Flagged));
        assert_eq!(rev2.parsed_check_data().flagged_reasons[0].field, SongReviewCheckField::Lyrics);

        // 3. > 3,500 chars routes directly to manual review as failed
        wait_lock().await;
        let r3 = submit_modify(&env.api, &base_modify_req(song.id, "空歌词占位", &"哈".repeat(3_501))).await;
        assert_eq!(run_worker(&env, get_mock_typesafe_client(), Utc::now()).await, 1);
        let rev3 = get_review(&env, r3).await;
        assert_eq!(rev3.status, song_publishing_review::STATUS_PENDING);
        assert_eq!(rev3.parsed_check_status(), Some(PublishContentCheckStatus::Failed));
        assert_eq!(rev3.parsed_check_data().errored_fields, vec![SongReviewCheckField::Lyrics]);
    })
    .await;
}

#[tokio::test]
async fn start_worker_wakes_on_notify_and_reports_pending_metrics() {
    with_test_environment_with(CHECKS_ON, |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let uploader = with_new_random_test_user(&mut env).await;
        let song = create_approved_song(&mut env, &uploader.token.access_token, &contributor.token.access_token, "NotifyWorker").await;
        wait_lock().await;

        let mut worker_state = env.app_state.clone();
        worker_state.content_checker = Some(Arc::new(new_content_checker(&env.pool, get_mock_typesafe_client()).await.unwrap()));
        let cancel = tokio_util::sync::CancellationToken::new();
        let handle = song_publish_check::start_worker(worker_state, cancel.clone());

        let review_id = submit_modify(&env.api, &base_modify_req(song.id, "唤醒自动过审", "正常歌词")).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while get_review(&env, review_id).await.status != song_publishing_review::STATUS_APPROVED {
            assert!(tokio::time::Instant::now() < deadline, "worker did not wake up in time");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        song_publish_check::report_pending(&env.pool, Utc::now()).await.unwrap();
        cancel.cancel();
        handle.await.unwrap();
    })
    .await;
}
