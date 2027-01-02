mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::publish_template;
use crate::common::{assert_is_ok, CommonParse, TestEnvironment};
use chrono::{Duration, Utc};
use common::with_test_environment;
use hachimi_world_server::db::email_outbox::{EmailOutbox, EmailOutboxDao};
use hachimi_world_server::service::approval_celebration;
use hachimi_world_server::service::email_outbox;
use hachimi_world_server::service::mailer::{EmailConfig, NotificationEmail};
use hachimi_world_server::util::redlock::RedLock;
use hachimi_world_server::web::routes::publish::review::{ApproveReviewReq, ReviewCommentCreateReq};
use hachimi_world_server::web::routes::publish::PublishResp;
use uuid::Uuid;

const MAINTAINER_EMAIL: &str = "maintainer@example.com";

fn disabled_email() -> EmailConfig {
    EmailConfig {
        disabled: true,
        host: "email.example.com".into(),
        username: "noreply@example.com".into(),
        password: "12345678".into(),
        no_reply_email: "noreply@example.com".into(),
        ..Default::default()
    }
}

/// Fails right away: nothing listens for SMTP on this host.
fn unreachable_email() -> EmailConfig {
    EmailConfig { disabled: false, host: "127.0.0.1".into(), ..disabled_email() }
}

async fn all_emails(env: &TestEnvironment) -> Vec<EmailOutbox> {
    sqlx::query_as::<_, EmailOutbox>("SELECT * FROM email_outbox ORDER BY id").fetch_all(&env.pool).await.unwrap()
}

async fn enqueue_committed(env: &TestEnvironment, to: &str) -> Uuid {
    let mut tx = env.pool.begin().await.unwrap();
    let id = email_outbox::enqueue(&mut tx, to, NotificationEmail { subject: "Subject".into(), body: "Body".into() }).await.unwrap();
    tx.commit().await.unwrap();
    id
}

#[tokio::test]
async fn test_review_flow_enqueues_emails_and_relay_sends_them() {
    with_test_environment(|mut env| async move {
        let uploader = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        env.api.set_token(uploader.token.access_token.clone());
        let mut req = publish_template(&env).await;
        req.title = "Outbox Song".into();
        let published: PublishResp = env.api.post("/publish/publish", &req).await.parse_resp().await.unwrap();

        // The uploader comments: only the contributor is emailed
        assert_is_ok(env.api.post("/publish/review/comment/create", &ReviewCommentCreateReq {
            review_id: published.review_id,
            content: "Please take a look".into(),
        }).await).await;

        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(env.api.post("/publish/review/approve", &ApproveReviewReq {
            review_id: published.review_id,
            comment: Some("Nice".into()),
        }).await).await;

        let emails = all_emails(&env).await;
        let summary: Vec<(&str, &str)> = emails.iter().map(|x| (x.to_address.as_str(), x.subject.as_str())).collect();
        let comment_subject = format!("稿件评论更新：{}", published.song_display_id);
        let celebration = approval_celebration::for_review(published.review_id, "Outbox Song", &published.song_display_id);
        assert_eq!(summary, vec![
            (MAINTAINER_EMAIL, "有新的稿件待审核"),
            (MAINTAINER_EMAIL, comment_subject.as_str()),
            (uploader.email.as_str(), "您的作品《Outbox Song》已收录"),
        ]);
        assert!(emails[2].body.contains(&format!("【{}】\n{}", celebration.title, celebration.body)) && emails[2].body.ends_with("附言：Nice"));
        assert!(emails.iter().all(|x| x.sent_time.is_none() && x.attempt_count == 0));

        let red_lock = RedLock::new(env.redis.clone()).unwrap();
        let attempted = email_outbox::relay(&env.pool, &red_lock, &disabled_email()).await.unwrap();
        assert_eq!(attempted, 3);
        assert!(all_emails(&env).await.iter().all(|x| x.sent_time.is_some() && x.attempt_count == 1 && x.last_error.is_none()));

        // Nothing is due anymore
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(email_outbox::relay(&env.pool, &red_lock, &disabled_email()).await.unwrap(), 0);
    }).await
}

#[tokio::test]
async fn test_rolled_back_email_is_never_sent() {
    with_test_environment(|env| async move {
        let mut tx = env.pool.begin().await.unwrap();
        email_outbox::enqueue(&mut tx, "a@example.com", NotificationEmail { subject: "S".into(), body: "B".into() }).await.unwrap();
        tx.rollback().await.unwrap();
        assert!(all_emails(&env).await.is_empty());
    }).await
}

#[tokio::test]
async fn test_failed_email_is_retried_then_given_up() {
    with_test_environment(|env| async move {
        let red_lock = RedLock::new(env.redis.clone()).unwrap();
        let id = enqueue_committed(&env, "a@example.com").await;

        assert_eq!(email_outbox::relay(&env.pool, &red_lock, &unreachable_email()).await.unwrap(), 1);
        let email = EmailOutboxDao::get_by_id(&env.pool, id).await.unwrap().unwrap();
        assert_eq!(email.attempt_count, 1);
        assert!(email.sent_time.is_none() && email.dead_time.is_none());
        assert!(email.last_error.is_some());
        assert!(email.available_time > Utc::now() + Duration::seconds(30), "retried after a delay");

        // Not due yet, so another run leaves it alone
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(email_outbox::relay(&env.pool, &red_lock, &unreachable_email()).await.unwrap(), 0);

        // The last allowed attempt fails too
        let mut last = email.clone();
        last.attempt_count = 7;
        last.available_time = Utc::now() - Duration::seconds(1);
        EmailOutboxDao::update_delivery(&env.pool, &last).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(email_outbox::relay(&env.pool, &red_lock, &unreachable_email()).await.unwrap(), 1);
        let email = EmailOutboxDao::get_by_id(&env.pool, id).await.unwrap().unwrap();
        assert_eq!(email.attempt_count, 8);
        assert!(email.dead_time.is_some() && email.sent_time.is_none());

        // Dead emails are not retried
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(email_outbox::relay(&env.pool, &red_lock, &disabled_email()).await.unwrap(), 0);
    }).await
}

#[tokio::test]
async fn test_relay_skips_while_another_replica_holds_the_lock() {
    with_test_environment(|env| async move {
        let red_lock = RedLock::new(env.redis.clone()).unwrap();
        enqueue_committed(&env, "a@example.com").await;

        let _held = red_lock.try_lock("email_outbox:relay").await.unwrap().unwrap();
        assert_eq!(email_outbox::relay(&env.pool, &red_lock, &disabled_email()).await.unwrap(), 0);
        assert!(all_emails(&env).await[0].sent_time.is_none());
    }).await
}

#[tokio::test]
async fn test_cleanup_deletes_old_sent_and_dead_emails() {
    with_test_environment(|env| async move {
        let now = Utc::now();
        let mut ids = Vec::new();
        for (sent_days_ago, dead_days_ago) in [(Some(31), None), (Some(29), None), (None, Some(91)), (None, Some(89)), (None, None)] {
            let id = enqueue_committed(&env, "a@example.com").await;
            let mut email = EmailOutboxDao::get_by_id(&env.pool, id).await.unwrap().unwrap();
            email.sent_time = sent_days_ago.map(|x| now - Duration::days(x));
            email.dead_time = dead_days_ago.map(|x| now - Duration::days(x));
            EmailOutboxDao::update_delivery(&env.pool, &email).await.unwrap();
            ids.push(id);
        }

        assert_eq!(email_outbox::cleanup(&env.pool).await.unwrap(), 2);
        let left: Vec<Uuid> = all_emails(&env).await.into_iter().map(|x| x.id).collect();
        assert_eq!(left, vec![ids[1], ids[3], ids[4]]);
    }).await
}

#[tokio::test]
async fn test_priority_ordering_sends_security_and_transactional_ahead_of_bulk() {
    with_test_environment(|env| async move {
        let now = Utc::now();
        let mut tx = env.pool.begin().await.unwrap();
        // Enqueued oldest-first in reverse priority order: campaign -> digest -> transactional -> security
        let campaign_id = email_outbox::enqueue_with_options(
            &mut tx,
            "c@example.com",
            NotificationEmail { subject: "Campaign".into(), body: "B".into() },
            email_outbox::EnqueueOptions {
                kind: email_outbox::EmailKind::Campaign,
                available_time: now - Duration::seconds(30),
                html_body: None,
                list_unsubscribe_url: None,
            },
        ).await.unwrap();
        let digest_id = email_outbox::enqueue_with_options(
            &mut tx,
            "d@example.com",
            NotificationEmail { subject: "Digest".into(), body: "B".into() },
            email_outbox::EnqueueOptions {
                kind: email_outbox::EmailKind::ActivityDigest,
                available_time: now - Duration::seconds(20),
                html_body: Some("<p>Custom HTML</p>".into()),
                list_unsubscribe_url: None,
            },
        ).await.unwrap();
        let tx_id = email_outbox::enqueue_at(
            &mut tx,
            "t@example.com",
            NotificationEmail { subject: "Review".into(), body: "B".into() },
            now - Duration::seconds(10),
        ).await.unwrap();
        let sec_id = email_outbox::enqueue_security_at(
            &mut tx,
            "s@example.com",
            NotificationEmail { subject: "Email Change".into(), body: "B".into() },
            now - Duration::seconds(5),
        ).await.unwrap();
        // Legacy/rolling-deploy row inserted by an older replica (kind/dispatch_rank NULL)
        let legacy_id = Uuid::now_v7();
        EmailOutboxDao::insert(
            &mut *tx,
            &EmailOutbox {
                id: legacy_id,
                to_address: "legacy@example.com".into(),
                subject: "Legacy".into(),
                body: "B".into(),
                kind: None,
                dispatch_rank: None,
                html_body: None,
                list_unsubscribe_url: None,
                available_time: now - Duration::seconds(1),
                attempt_count: 0,
                sent_time: None,
                dead_time: None,
                error_kind: None,
                last_error: None,
                create_time: now,
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let pending = EmailOutboxDao::list_pending_available_at(&env.pool, now, 20).await.unwrap();
        let ordered_ids: Vec<Uuid> = pending.iter().map(|e| e.id).collect();
        assert_eq!(
            ordered_ids,
            vec![legacy_id, sec_id, tx_id, digest_id, campaign_id],
            "legacy NULL rows (NULLS FIRST) and security (0) > transactional (10) > activity_digest (20) > campaign (30)"
        );

        // Even if only the legacy NULL row remains alongside bulk rows, preemption still sees it
        EmailOutboxDao::delete_pending_by_ids(&env.pool, &[sec_id, tx_id]).await.unwrap();
        assert!(
            EmailOutboxDao::exists_pending_before_rank_at(
                &env.pool,
                now,
                email_outbox::EmailKind::ActivityDigest.dispatch_rank(),
            )
            .await
            .unwrap()
        );
        let red_lock = RedLock::new(env.redis.clone()).unwrap();
        assert_eq!(email_outbox::relay(&env.pool, &red_lock, &disabled_email()).await.unwrap(), 3);
        let sent_legacy = EmailOutboxDao::get_by_id(&env.pool, legacy_id).await.unwrap().unwrap();
        assert!(sent_legacy.sent_time.is_some());
    }).await
}

#[tokio::test]
async fn test_hard_bounce_stops_immediately_and_suppresses_subsequent_bulk_sends() {
    with_test_environment(|env| async move {
        let red_lock = RedLock::new(env.redis.clone()).unwrap();
        let now = Utc::now();

        // Invalid recipient syntax triggers immediate HardBounce (0 retries) and records address suppression
        let mut tx = env.pool.begin().await.unwrap();
        let bad_id = email_outbox::enqueue(&mut tx, "not-an-email-address", NotificationEmail {
            subject: "Bad".into(),
            body: "Body".into(),
        }).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(
            email_outbox::relay_with_pacing(&env.pool, &red_lock, &unreachable_email(), std::time::Duration::ZERO)
                .await
                .unwrap(),
            1
        );
        let bad = EmailOutboxDao::get_by_id(&env.pool, bad_id).await.unwrap().unwrap();
        assert_eq!(bad.attempt_count, 1);
        assert!(bad.dead_time.is_some(), "hard bounce must stop on first attempt without retrying");
        assert_eq!(bad.error_kind.as_deref(), Some("hard_bounce"));
        assert!(
            hachimi_world_server::service::email_preferences::is_address_suppressed(
                &env.pool,
                "NOT-AN-EMAIL-ADDRESS "
            )
            .await
            .unwrap(),
            "address suppression must be recorded case-insensitively"
        );

        // Manually suppress a valid email address and verify optional bulk/digest sends are skipped before SMTP.
        hachimi_world_server::service::email_preferences::record_address_suppression(
            &env.pool,
            "bounced@qq.com",
            hachimi_world_server::service::email_preferences::REASON_HARD_BOUNCE,
            Some(550),
            Some("550 5.1.1 User not found"),
            now,
        )
        .await
        .unwrap();

        let mut tx = env.pool.begin().await.unwrap();
        let bulk_id = email_outbox::enqueue_with_options(
            &mut tx,
            "Bounced@QQ.com",
            NotificationEmail { subject: "Digest".into(), body: "Body".into() },
            email_outbox::EnqueueOptions {
                kind: email_outbox::EmailKind::ActivityDigest,
                available_time: now,
                html_body: None,
                list_unsubscribe_url: None,
            },
        ).await.unwrap();
        tx.commit().await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            email_outbox::relay_with_pacing(&env.pool, &red_lock, &disabled_email(), std::time::Duration::ZERO)
                .await
                .unwrap(),
            1
        );

        let bulk_after = EmailOutboxDao::get_by_id(&env.pool, bulk_id).await.unwrap().unwrap();
        assert_eq!(bulk_after.attempt_count, 0, "suppressed bulk email is skipped before SMTP");
        assert!(bulk_after.dead_time.is_some() && bulk_after.sent_time.is_none());
        assert_eq!(bulk_after.error_kind.as_deref(), Some("suppressed"));

        // A mandatory security email is NOT blocked by suppression and self-heals the hard-bounce record on success.
        let mut tx = env.pool.begin().await.unwrap();
        let sec_id = email_outbox::enqueue_security(
            &mut tx,
            "Bounced@QQ.com",
            NotificationEmail { subject: "Security Alert".into(), body: "Body".into() },
        ).await.unwrap();
        tx.commit().await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            email_outbox::relay_with_pacing(&env.pool, &red_lock, &disabled_email(), std::time::Duration::ZERO)
                .await
                .unwrap(),
            1
        );

        let sec_after = EmailOutboxDao::get_by_id(&env.pool, sec_id).await.unwrap().unwrap();
        assert!(sec_after.sent_time.is_some(), "mandatory security email is not blocked by bulk suppression");
        assert!(
            !hachimi_world_server::service::email_preferences::is_address_suppressed(
                &env.pool,
                "bounced@qq.com"
            )
            .await
            .unwrap(),
            "successful mandatory delivery must self-heal prior hard_bounce suppression"
        );

        // Subsequent bulk email to the recovered address now delivers normally.
        let mut tx = env.pool.begin().await.unwrap();
        let recovered_bulk_id = email_outbox::enqueue_with_options(
            &mut tx,
            "Bounced@QQ.com",
            NotificationEmail { subject: "Digest After Recovery".into(), body: "Body".into() },
            email_outbox::EnqueueOptions {
                kind: email_outbox::EmailKind::ActivityDigest,
                available_time: now,
                html_body: None,
                list_unsubscribe_url: None,
            },
        ).await.unwrap();
        tx.commit().await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            email_outbox::relay_with_pacing(&env.pool, &red_lock, &disabled_email(), std::time::Duration::ZERO)
                .await
                .unwrap(),
            1
        );
        let recovered_bulk = EmailOutboxDao::get_by_id(&env.pool, recovered_bulk_id).await.unwrap().unwrap();
        assert!(recovered_bulk.sent_time.is_some());

        // Non-hard-bounce suppressions (e.g. spam_complaint) must NOT be cleared by mandatory delivery.
        hachimi_world_server::service::email_preferences::record_address_suppression(
            &env.pool,
            "complained@qq.com",
            hachimi_world_server::service::email_preferences::REASON_SPAM_COMPLAINT,
            None,
            Some("user reported spam"),
            now,
        )
        .await
        .unwrap();
        let mut tx = env.pool.begin().await.unwrap();
        email_outbox::enqueue_security(
            &mut tx,
            "complained@qq.com",
            NotificationEmail { subject: "Security Alert".into(), body: "Body".into() },
        ).await.unwrap();
        tx.commit().await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            email_outbox::relay_with_pacing(&env.pool, &red_lock, &disabled_email(), std::time::Duration::ZERO)
                .await
                .unwrap(),
            1
        );
        assert!(
            hachimi_world_server::service::email_preferences::is_address_suppressed(
                &env.pool,
                "complained@qq.com"
            )
            .await
            .unwrap(),
            "spam_complaint suppression must remain active even after mandatory delivery"
        );
    }).await
}

#[tokio::test]
async fn test_bulk_soft_bounce_gives_up_after_three_attempts() {
    with_test_environment(|env| async move {
        let red_lock = RedLock::new(env.redis.clone()).unwrap();
        let now = Utc::now();
        let mut tx = env.pool.begin().await.unwrap();
        let id = email_outbox::enqueue_with_options(
            &mut tx,
            "listener@example.com",
            NotificationEmail { subject: "Campaign".into(), body: "Body".into() },
            email_outbox::EnqueueOptions {
                kind: email_outbox::EmailKind::Campaign,
                available_time: now,
                html_body: None,
                list_unsubscribe_url: None,
            },
        ).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(
            email_outbox::relay_with_pacing(&env.pool, &red_lock, &unreachable_email(), std::time::Duration::ZERO)
                .await
                .unwrap(),
            1
        );
        let mut row = EmailOutboxDao::get_by_id(&env.pool, id).await.unwrap().unwrap();
        assert_eq!(row.attempt_count, 1);
        assert!(row.dead_time.is_none());
        assert_eq!(row.error_kind.as_deref(), Some("soft_bounce"));

        // Jump to attempt 3 (final attempt for bulk/digest lanes)
        row.attempt_count = 2;
        row.available_time = Utc::now() - Duration::seconds(1);
        EmailOutboxDao::update_delivery(&env.pool, &row).await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            email_outbox::relay_with_pacing(&env.pool, &red_lock, &unreachable_email(), std::time::Duration::ZERO)
                .await
                .unwrap(),
            1
        );
        let final_row = EmailOutboxDao::get_by_id(&env.pool, id).await.unwrap().unwrap();
        assert_eq!(final_row.attempt_count, 3);
        assert!(final_row.dead_time.is_some());
    }).await
}

#[tokio::test]
async fn test_config_error_dead_letters_without_suppressing_and_bulk_pacing_applies() {
    with_test_environment(|env| async move {
        let red_lock = RedLock::new(env.redis.clone()).unwrap();
        let now = Utc::now();

        // 1. A malformed list_unsubscribe_url in DB fails with ConfigError on attempt 1 without suppressing the address.
        let bad_url_id = Uuid::now_v7();
        EmailOutboxDao::insert(
            &env.pool,
            &EmailOutbox {
                id: bad_url_id,
                to_address: "configerr@example.com".into(),
                subject: "Digest".into(),
                body: "Body".into(),
                kind: Some(email_outbox::EmailKind::ActivityDigest.as_str().into()),
                dispatch_rank: Some(email_outbox::EmailKind::ActivityDigest.dispatch_rank()),
                html_body: None,
                list_unsubscribe_url: Some("http://evil.example.com/unsub".into()),
                available_time: now,
                attempt_count: 0,
                sent_time: None,
                dead_time: None,
                error_kind: None,
                last_error: None,
                create_time: now,
            },
        )
        .await
        .unwrap();

        // 2. Two valid bulk emails spaced by `bulk_min_interval` (30ms) both succeed and respect pacing.
        let valid_unsub = hachimi_world_server::service::mailer::ValidatedUnsubscribeUrl::parse(
            "https://api.hachimi.world/email/unsubscribe?token=v1.a.b",
        )
        .unwrap();
        let mut tx = env.pool.begin().await.unwrap();
        let bulk1 = email_outbox::enqueue_with_options(
            &mut tx,
            "paced1@example.com",
            NotificationEmail { subject: "D1".into(), body: "B1".into() },
            email_outbox::EnqueueOptions {
                kind: email_outbox::EmailKind::ActivityDigest,
                available_time: now,
                html_body: Some("<p>D1</p>".into()),
                list_unsubscribe_url: Some(valid_unsub.clone()),
            },
        )
        .await
        .unwrap();
        let bulk2 = email_outbox::enqueue_with_options(
            &mut tx,
            "paced2@example.com",
            NotificationEmail { subject: "D2".into(), body: "B2".into() },
            email_outbox::EnqueueOptions {
                kind: email_outbox::EmailKind::ActivityDigest,
                available_time: now,
                html_body: None,
                list_unsubscribe_url: Some(valid_unsub),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let started = std::time::Instant::now();
        let attempted = email_outbox::relay_with_pacing(
            &env.pool,
            &red_lock,
            &disabled_email(),
            std::time::Duration::from_millis(30),
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(attempted, 3);
        assert!(
            elapsed >= std::time::Duration::from_millis(25),
            "bulk pacing interval must separate consecutive bulk sends (elapsed: {elapsed:?})"
        );

        let bad_row = EmailOutboxDao::get_by_id(&env.pool, bad_url_id).await.unwrap().unwrap();
        assert_eq!(bad_row.attempt_count, 1);
        assert!(bad_row.dead_time.is_some() && bad_row.sent_time.is_none());
        assert_eq!(bad_row.error_kind.as_deref(), Some("config_error"));
        assert!(
            !hachimi_world_server::service::email_preferences::is_address_suppressed(
                &env.pool,
                "configerr@example.com"
            )
            .await
            .unwrap(),
            "ConfigError must not permanently suppress the recipient address"
        );

        assert!(EmailOutboxDao::get_by_id(&env.pool, bulk1).await.unwrap().unwrap().sent_time.is_some());
        assert!(EmailOutboxDao::get_by_id(&env.pool, bulk2).await.unwrap().unwrap().sent_time.is_some());
    }).await
}
