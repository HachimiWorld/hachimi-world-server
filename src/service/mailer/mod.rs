use crate::service::approval_celebration;
use lettre::message::header::{ContentTransferEncoding, ContentType};
use lettre::message::{Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{SmtpTransport, Transport};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

pub const METRIC_AUTH_EMAIL_SEND_DURATION: &str = "auth_email_send_duration_seconds";
pub const AUTH_EMAIL_DURATION_BUCKETS: &[f64] = &[0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailConfig {
    #[serde(default)]
    pub disabled: bool,
    pub host: String,
    pub username: String,
    pub password: String,
    pub no_reply_email: String,
}

const EMAIL_TEMPLATE: &str = include_str!("templates/code_mail_template_zh.html");
const EMAIL_PLAIN_TEMPLATE: &str = include_str!("templates/code_mail_template_zh.txt");
const EMAIL_NOTIFICATION_TEMPLATE: &str = include_str!("templates/general_notification_zh.html");
const SMTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Formats the verification-code subject with the 6-digit code placed first so mobile lock-screen
/// banners and desktop notifications display the code without opening the mail client.
/// @since 261217
pub fn verification_code_subject(code: &str) -> String {
    format!("{code} 是你的基米天堂验证码")
}

/// Maps an email address into a closed, low-cardinality provider bucket safe for Prometheus labels.
/// @since 261217
pub fn classify_email_provider(email: &str) -> &'static str {
    let Some((_, raw_domain)) = email.trim().rsplit_once('@') else {
        return "other";
    };
    match raw_domain.to_ascii_lowercase().as_str() {
        "qq.com" | "vip.qq.com" | "foxmail.com" => "qq",
        "163.com" | "vip.163.com" => "163",
        "126.com" | "yeah.net" => "126",
        "gmail.com" | "googlemail.com" => "gmail",
        "outlook.com" | "hotmail.com" | "live.com" | "msn.com" => "outlook",
        "icloud.com" | "me.com" | "mac.com" => "icloud",
        _ => "other",
    }
}

pub async fn send_verification_code(
    cfg: &EmailConfig,
    to: &str,
    code: &str,
) -> anyhow::Result<()> {
    let start = Instant::now();
    let provider_bucket = classify_email_provider(to);

    if cfg.disabled {
        metrics::histogram!(
            METRIC_AUTH_EMAIL_SEND_DURATION,
            "provider_bucket" => provider_bucket,
            "outcome" => "ok",
        )
        .record(start.elapsed().as_secs_f64());
        return Ok(());
    }

    let cfg_cloned = cfg.clone();
    let to_owned = to.trim().to_string();
    let code_owned = code.to_string();

    let send_res = tokio::task::spawn_blocking(move || {
        send_verification_code_blocking(&cfg_cloned, &to_owned, &code_owned)
    })
    .await?;

    let outcome = if send_res.is_ok() { "ok" } else { "error" };
    metrics::histogram!(
        METRIC_AUTH_EMAIL_SEND_DURATION,
        "provider_bucket" => provider_bucket,
        "outcome" => outcome,
    )
    .record(start.elapsed().as_secs_f64());

    send_res
}

fn send_verification_code_blocking(cfg: &EmailConfig, to: &str, code: &str) -> anyhow::Result<()> {
    let html_content = EMAIL_TEMPLATE.replace("{{VERIFICATION_CODE}}", code);
    let plain_content = EMAIL_PLAIN_TEMPLATE.replace("{{VERIFICATION_CODE}}", code);

    let email_msg = lettre::Message::builder()
        .from(Mailbox::new(
            Some("基米天堂".to_string()),
            cfg.no_reply_email.parse()?,
        ))
        .to(Mailbox::new(None, to.parse()?))
        .subject(verification_code_subject(code))
        .multipart(
            MultiPart::alternative()
                .singlepart(SinglePart::plain(plain_content))
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::TEXT_HTML)
                        .header(ContentTransferEncoding::Base64)
                        .body(html_content),
                ),
        )?;

    let creds = Credentials::new(cfg.username.clone(), cfg.password.clone());

    let mailer = SmtpTransport::relay(cfg.host.as_str())?
        .credentials(creds)
        .timeout(Some(SMTP_TIMEOUT))
        .build();
    mailer.send(&email_msg)?;
    Ok(())
}

/// A plain-text email; the HTML part is generated from it when sending.
/// @since 261006
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEmail {
    pub subject: String,
    pub body: String,
}

/// Blocks until the SMTP server accepts the email or `SMTP_TIMEOUT` passes. Call it off the async
/// runtime, e.g. with `spawn_blocking`.
pub fn send_notification_blocking(cfg: &EmailConfig, to: &str, email: &NotificationEmail) -> anyhow::Result<()> {
    if cfg.disabled { return Ok(()) }

    let html_content = EMAIL_NOTIFICATION_TEMPLATE.replace("{{CONTENT}}", &askama_escape::escape(&email.body, askama_escape::Html).to_string().replace("\n", "<br>"));
    let email_msg = lettre::Message::builder()
        .from(Mailbox::new(
            Some("基米天堂".to_string()),
            cfg.no_reply_email.parse()?,
        ))
        .to(Mailbox::new(None, to.parse()?))
        .subject(email.subject.as_str())
        .multipart(MultiPart::alternative()
            .singlepart(SinglePart::plain(email.body.clone()))
            .singlepart(SinglePart::builder()
                .header(ContentType::TEXT_HTML)
                .header(ContentTransferEncoding::Base64)
                .body(html_content)
            )
        )?;

    let creds = Credentials::new(cfg.username.clone(), cfg.password.clone());

    let mailer = SmtpTransport::relay(cfg.host.as_str())?
        .credentials(creds)
        .timeout(Some(SMTP_TIMEOUT))
        .build();
    mailer.send(&email_msg)?;
    Ok(())
}

/// Uses the same celebration as the in-app notification of this review. The subject stays plain,
/// so the email isn't mistaken for marketing; the celebration's title heads the body instead.
pub fn review_approved_email(
    review_id: i64,
    song_display_id: &str,
    song_title: &str,
    user_name: &str,
    comment: Option<&str>,
) -> NotificationEmail {
    let celebration = approval_celebration::for_review(review_id, song_title, song_display_id);
    NotificationEmail {
        subject: format!("您的作品《{song_title}》已收录"),
        body: format!(
            "亲爱的 {user_name}：\n\n【{}】\n{}{}",
            celebration.title,
            celebration.body,
            comment.map(|c| format!("\n\n附言：{c}")).unwrap_or_default()
        ),
    }
}

pub fn review_rejected_email(
    song_display_id: &str,
    song_title: &str,
    user_name: &str,
    comment: &str,
) -> NotificationEmail {
    NotificationEmail {
        subject: "您提交的作品已被退回".to_string(),
        body: format!(
            "亲爱的 {user_name}：\n\n很抱歉，您提交的作品《{song_title}》({song_display_id}) 已被退回。\n\n审核留言：{comment}"
        ),
    }
}

pub fn review_modify_approved_email(
    song_display_id: &str,
    user_name: &str,
    comment: Option<&str>,
) -> NotificationEmail {
    NotificationEmail {
        subject: "您的作品编辑请求已通过".to_string(),
        body: format!(
            "亲爱的 {user_name}：\n\n您的作品编辑请求 ({song_display_id}) 已通过。{}",
            comment.map(|c| format!("\n\n审核留言：{c}")).unwrap_or_default()
        ),
    }
}

pub fn review_modify_rejected_email(
    song_display_id: &str,
    user_name: &str,
    comment: &str,
) -> NotificationEmail {
    NotificationEmail {
        subject: "您的作品编辑请求未通过".to_string(),
        body: format!(
            "亲爱的 {user_name}：\n\n很抱歉，您的作品编辑请求 ({song_display_id}) 未通过。\n\n审核留言：{comment}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use crate::service::mailer::{
        classify_email_provider, review_approved_email, review_rejected_email,
        send_notification_blocking, send_verification_code, verification_code_subject, EmailConfig,
    };
    use std::fs;

    #[test]
    fn puts_verification_code_at_front_of_subject() {
        let subject = verification_code_subject("482910");
        assert!(subject.starts_with("482910 "));
        assert!(subject.contains("基米天堂"));
    }

    #[test]
    fn buckets_email_providers_with_closed_cardinality() {
        assert_eq!(classify_email_provider("12345@QQ.com"), "qq");
        assert_eq!(classify_email_provider("a@foxmail.com"), "qq");
        assert_eq!(classify_email_provider("a@163.com"), "163");
        assert_eq!(classify_email_provider("a@126.com"), "126");
        assert_eq!(classify_email_provider("a@gmail.com"), "gmail");
        assert_eq!(classify_email_provider("a@outlook.com"), "outlook");
        assert_eq!(classify_email_provider("a@icloud.com"), "icloud");
        assert_eq!(classify_email_provider("a@custom-domain.org"), "other");
        assert_eq!(classify_email_provider("not-an-email"), "other");
    }

    #[ignore]
    #[tokio::test]
    async fn test() {
        // Not testable without a real server, ignore this
        let content = fs::read_to_string("../../../.local/config.yaml").unwrap();
        let value = yaml_serde::from_str::<yaml_serde::Value>(content.as_str()).unwrap();
        let cfg: EmailConfig = yaml_serde::from_value(value["email"].clone()).unwrap();
        send_verification_code(&cfg, "mail@example.com", "114514").await.unwrap();
        send_notification_blocking(&cfg, "mail@example.com", &review_approved_email(1, "JM-1111", "哈基哈基2", "我不是神人", Some("非常好听"))).unwrap();
        send_notification_blocking(&cfg, "mail@example.com", &review_rejected_email("JM-1111", "哈基哈基", "我不是神人", "请修改标题")).unwrap();
    }
}
