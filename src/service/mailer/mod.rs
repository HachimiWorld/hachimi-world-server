use crate::db::email_outbox::DispatchRank;
use crate::service::approval_celebration;
use anyhow::{anyhow, bail};
use lettre::message::header::{ContentTransferEncoding, ContentType, Header, HeaderName, HeaderValue};
use lettre::message::{Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Address, SmtpTransport, Transport};
use serde::{Deserialize, Serialize};
use std::error::Error as StdError;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

pub const METRIC_AUTH_EMAIL_SEND_DURATION: &str = "auth_email_send_duration_seconds";
pub const AUTH_EMAIL_DURATION_BUCKETS: &[f64] = &[0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];

const DEFAULT_SMTP_TIMEOUT_SECS: u64 = 10;

const EMAIL_TEMPLATE: &str = include_str!("templates/code_mail_template_zh.html");
const EMAIL_PLAIN_TEMPLATE: &str = include_str!("templates/code_mail_template_zh.txt");
const EMAIL_NOTIFICATION_TEMPLATE: &str = include_str!("templates/general_notification_zh.html");

/// Closed classification of outgoing emails, determining queue dispatch rank, sender identity
/// (`From` / `Reply-To`), retry policy, and low-cardinality metric labels.
/// @since 261219
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmailKind {
    /// Verification codes, account security alerts, and undo links.
    Security,
    /// Core workflow outcomes (e.g. song review results).
    Transactional,
    /// Batched or priority community interaction reminders (#1771).
    ActivityDigest,
    /// Dormant user recall and community highlight emails (#1569).
    Campaign,
}

impl EmailKind {
    pub const ALL: [Self; 4] = [
        Self::Security,
        Self::Transactional,
        Self::ActivityDigest,
        Self::Campaign,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Security => "security",
            Self::Transactional => "transactional",
            Self::ActivityDigest => "activity_digest",
            Self::Campaign => "campaign",
        }
    }

    pub const fn dispatch_rank(self) -> DispatchRank {
        match self {
            Self::Security => DispatchRank::new(0),
            Self::Transactional => DispatchRank::new(10),
            Self::ActivityDigest => DispatchRank::new(20),
            Self::Campaign => DispatchRank::new(30),
        }
    }

    /// Mandatory account-security and core transactional notices that never carry
    /// `List-Unsubscribe`, never yield to bulk pacing, retry with full attempts, and self-heal
    /// stale hard-bounce suppressions on successful delivery.
    pub const fn is_mandatory(self) -> bool {
        matches!(self, Self::Security | Self::Transactional)
    }

    /// Optional digest/campaign bulk lanes subject to pacing, OTP yield, bounce suppression,
    /// and mid-batch preemption by mandatory emails.
    pub const fn is_bulk(self) -> bool {
        !self.is_mandatory()
    }

    pub fn default_from_name(self) -> &'static str {
        match self {
            Self::ActivityDigest => "基米天堂通知",
            Self::Security | Self::Transactional | Self::Campaign => "基米天堂",
        }
    }

    /// Mandatory security and core transactional notices must never carry `List-Unsubscribe`,
    /// preventing users from accidentally muting verification codes or submission verdicts.
    pub const fn allows_list_unsubscribe(self) -> bool {
        self.is_bulk()
    }

    pub fn from_stored(raw: &str) -> Self {
        match raw {
            "security" => Self::Security,
            "transactional" => Self::Transactional,
            "activity_digest" => Self::ActivityDigest,
            "campaign" => Self::Campaign,
            _ => Self::Transactional,
        }
    }

    pub fn sanitize_label(raw: &str) -> &'static str {
        match raw {
            "security" => "security",
            "transactional" => "transactional",
            "activity_digest" => "activity_digest",
            "campaign" => "campaign",
            _ => "other",
        }
    }
}

/// Per-lane sender identity override under `email.lanes.<kind>`.
/// @since 261221
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailLaneCfg {
    /// Sender address (`From:` & envelope `MAIL FROM`). Defaults to `email.no_reply_email` when omitted.
    #[serde(default)]
    pub from_email: Option<String>,
    /// Display name (`From: Display Name <addr>`). Defaults to `"基米天堂通知"` for `activity_digest` and `"基米天堂"` otherwise.
    #[serde(default)]
    pub from_name: Option<String>,
    /// Optional `Reply-To:` address (e.g. `support@hachimi.world`). When configured, notification HTML
    /// emails render a calm reply-supported footer instead of `"此为系统邮件，请勿回复。"`.
    #[serde(default)]
    pub reply_to: Option<String>,
}

/// Optional per-lane overrides under `email.lanes`.
/// @since 261221
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailLanesCfg {
    #[serde(default)]
    pub security: EmailLaneCfg,
    #[serde(default)]
    pub transactional: EmailLaneCfg,
    #[serde(default)]
    pub activity_digest: EmailLaneCfg,
    #[serde(default)]
    pub campaign: EmailLaneCfg,
}

impl EmailLanesCfg {
    pub fn get(&self, kind: EmailKind) -> &EmailLaneCfg {
        match kind {
            EmailKind::Security => &self.security,
            EmailKind::Transactional => &self.transactional,
            EmailKind::ActivityDigest => &self.activity_digest,
            EmailKind::Campaign => &self.campaign,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmailConfig {
    #[serde(default)]
    pub disabled: bool,
    pub host: String,
    pub username: String,
    pub password: String,
    pub no_reply_email: String,
    /// Optional per-lane sender identity (`from_email`, `from_name`, `reply_to`) overrides.
    /// @since 261221
    #[serde(default)]
    pub lanes: EmailLanesCfg,
}

/// Validated sender identity resolved for a single [EmailKind].
/// @since 261221
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSenderProfile {
    pub kind: EmailKind,
    pub from_name: String,
    pub from_email: String,
    pub from_address: Address,
    pub reply_to_email: Option<String>,
    pub reply_to_address: Option<Address>,
}

impl EmailConfig {
    /// Resolves and validates the sender identity for `kind`.
    /// @since 261221
    pub fn resolve_lane(&self, kind: EmailKind) -> Result<ResolvedSenderProfile, SmtpDeliveryError> {
        let lane = self.lanes.get(kind);

        let from_email = lane
            .from_email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.no_reply_email.trim())
            .to_string();
        let from_address: Address = from_email.parse().map_err(|e| SmtpDeliveryError {
            kind: DeliveryErrorKind::ConfigError,
            smtp_code: None,
            message: format!("invalid from_email `{from_email}` on lane `{}`: {e}", kind.as_str()),
        })?;

        let from_name = lane
            .from_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| kind.default_from_name())
            .to_string();

        let (reply_to_email, reply_to_address) = match lane
            .reply_to
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => {
                let addr: Address = raw.parse().map_err(|e| SmtpDeliveryError {
                    kind: DeliveryErrorKind::ConfigError,
                    smtp_code: None,
                    message: format!("invalid reply_to `{raw}` on lane `{}`: {e}", kind.as_str()),
                })?;
                (Some(raw.to_string()), Some(addr))
            }
            None => (None, None),
        };

        Ok(ResolvedSenderProfile {
            kind,
            from_name,
            from_email,
            from_address,
            reply_to_email,
            reply_to_address,
        })
    }

    /// Validates all four lanes eagerly (called at server startup).
    /// @since 261221
    pub fn validate(&self) -> anyhow::Result<()> {
        for kind in EmailKind::ALL {
            self.resolve_lane(kind)
                .map_err(|e| anyhow!("invalid email configuration: {}", e.message))?;
        }
        Ok(())
    }
}

/// Reuses a single built [SmtpTransport] across emails in one relay run so pooled TLS connections
/// are reused instead of re-handshaking on every message.
/// @since 261221
#[derive(Clone, Default)]
pub struct SmtpTransportCache {
    inner: Arc<Mutex<Option<SmtpTransport>>>,
}

impl SmtpTransportCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_or_try_init(&self, cfg: &EmailConfig) -> Result<SmtpTransport, SmtpDeliveryError> {
        let mut guard = self.inner.lock().expect("smtp transport cache poisoned");
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        let built = build_smtp_transport(cfg)?;
        *guard = Some(built.clone());
        Ok(built)
    }
}

fn build_smtp_transport(cfg: &EmailConfig) -> Result<SmtpTransport, SmtpDeliveryError> {
    let host = cfg.host.trim();
    let creds = Credentials::new(cfg.username.clone(), cfg.password.clone());
    let timeout = Duration::from_secs(DEFAULT_SMTP_TIMEOUT_SECS);
    let builder = SmtpTransport::relay(host).map_err(|e| SmtpDeliveryError {
        kind: DeliveryErrorKind::ConfigError,
        smtp_code: None,
        message: format!("invalid SMTP relay host `{host}`: {e}"),
    })?;
    Ok(builder.credentials(creds).timeout(Some(timeout)).build())
}

static ACTIVE_AUTH_SENDS: AtomicUsize = AtomicUsize::new(0);

struct ActiveAuthSendGuard;

impl ActiveAuthSendGuard {
    fn acquire() -> Self {
        ACTIVE_AUTH_SENDS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ActiveAuthSendGuard {
    fn drop(&mut self) {
        ACTIVE_AUTH_SENDS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Returns `true` while a direct verification-code email is actively transmitting, so lower-priority
/// outbox bulk/digest lanes using the default shared MTA can yield immediately.
/// @since 261219
pub fn is_auth_send_active() -> bool {
    ACTIVE_AUTH_SENDS.load(Ordering::Acquire) > 0
}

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

/// Validated HTTPS (or local test HTTP) URL safe to place inside RFC 8058 `List-Unsubscribe: <...>`.
/// Rejects CR/LF, angle brackets, whitespace, credentials, and non-HTTPS external schemes at construction.
/// @since 261219
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedUnsubscribeUrl(String);

impl ValidatedUnsubscribeUrl {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("List-Unsubscribe URL must not be empty");
        }
        if trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>'))
        {
            bail!("List-Unsubscribe URL contains forbidden header characters");
        }
        let parsed = Url::parse(trimmed).map_err(|e| anyhow!("invalid List-Unsubscribe URL: {e}"))?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            bail!("List-Unsubscribe URL must not contain credentials");
        }
        match parsed.scheme() {
            "https" => {}
            "http" => {
                let is_local = matches!(
                    parsed.host_str(),
                    Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
                );
                if !is_local {
                    bail!("List-Unsubscribe URL must use https for non-localhost hosts");
                }
            }
            other => bail!("unsupported List-Unsubscribe URL scheme: {other}"),
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone)]
struct ListUnsubscribeHeader(ValidatedUnsubscribeUrl);

impl Header for ListUnsubscribeHeader {
    fn name() -> HeaderName {
        HeaderName::new_from_ascii_str("List-Unsubscribe")
    }

    fn parse(s: &str) -> Result<Self, Box<dyn StdError + Send + Sync>> {
        let inner = s.trim().trim_start_matches('<').trim_end_matches('>');
        let validated = ValidatedUnsubscribeUrl::parse(inner)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
        Ok(Self(validated))
    }

    fn display(&self) -> HeaderValue {
        HeaderValue::new(Self::name(), format!("<{}>", self.0.as_str()))
    }
}

#[derive(Clone)]
struct ListUnsubscribePostHeader;

impl Header for ListUnsubscribePostHeader {
    fn name() -> HeaderName {
        HeaderName::new_from_ascii_str("List-Unsubscribe-Post")
    }

    fn parse(s: &str) -> Result<Self, Box<dyn StdError + Send + Sync>> {
        if s.trim().eq_ignore_ascii_case("List-Unsubscribe=One-Click") {
            Ok(Self)
        } else {
            Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid List-Unsubscribe-Post value",
            )))
        }
    }

    fn display(&self) -> HeaderValue {
        HeaderValue::new(Self::name(), "List-Unsubscribe=One-Click".to_string())
    }
}

/// Classification of SMTP delivery failures so permanent 5xx user-unknown bounces stop immediately
/// without damaging shared MTA IP reputation.
/// @since 261219
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryErrorKind {
    /// Permanent recipient failure (e.g. `550 User unknown`). 0 retries + record address suppression.
    HardBounce,
    /// Permanent content/policy rejection (`554`, `DT:SPM`, spam block). 0 retries on this message,
    /// without permanently blacklisting the user's address.
    PolicyBlock,
    /// Transient network, TLS, timeout, or `4xx` throttling failure. Retry with exponential backoff.
    SoftBounce,
    /// Local message formatting or configuration error. Non-retryable.
    ConfigError,
}

impl DeliveryErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HardBounce => "hard_bounce",
            Self::PolicyBlock => "policy_block",
            Self::SoftBounce => "soft_bounce",
            Self::ConfigError => "config_error",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SmtpDeliveryError {
    pub kind: DeliveryErrorKind,
    pub smtp_code: Option<u16>,
    pub message: String,
}

impl std::fmt::Display for SmtpDeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.kind.as_str(), self.message)
    }
}

impl StdError for SmtpDeliveryError {}

/// Classifies an SMTP code and message text into [DeliveryErrorKind].
///
/// Errs conservatively on unknown `5xx` responses: only returns [DeliveryErrorKind::HardBounce]
/// (which permanently suppresses the recipient address) when explicit recipient-nonexistent or
/// RFC 3463 `5.1.*` mailbox-invalid signals are present. Transient `552` quota errors retry as
/// [DeliveryErrorKind::SoftBounce], and unrecognized `550`/`554`/`5xx` rejections fail as
/// [DeliveryErrorKind::PolicyBlock] (no retry, no permanent address suppression).
/// @since 261219
pub fn classify_smtp_failure(smtp_code: Option<u16>, message: &str) -> DeliveryErrorKind {
    let lower = message.to_ascii_lowercase();
    let looks_like_policy = lower.contains("5.7.")
        || lower.contains("content denied")
        || lower.contains("dt:spm")
        || lower.contains("spam")
        || lower.contains("policy")
        || lower.contains("blacklisted")
        || lower.contains("blocked")
        || lower.contains("frequency")
        || lower.contains("rate limit")
        || lower.contains("too many")
        || lower.contains("reputation")
        || lower.contains("unsolicited");
    let looks_like_recipient = lower.contains("5.1.1")
        || lower.contains("5.1.2")
        || lower.contains("5.1.3")
        || lower.contains("5.1.6")
        || lower.contains("5.1.10")
        || lower.contains("user unknown")
        || lower.contains("unknown user")
        || lower.contains("user not found")
        || lower.contains("no such user")
        || lower.contains("does not exist")
        || lower.contains("mailbox unavailable")
        || lower.contains("mailbox not found")
        || lower.contains("bad destination mailbox")
        || lower.contains("invalid recipient")
        || lower.contains("invalid address")
        || lower.contains("account disabled")
        || lower.contains("account inactive")
        || lower.contains("recipient address rejected")
        || lower.contains("recipient rejected")
        || message.contains("用户不存在")
        || message.contains("账号不存在")
        || message.contains("邮箱不存在");
    let looks_like_message_too_large = lower.contains("5.2.3")
        || lower.contains("5.3.4")
        || lower.contains("message size")
        || lower.contains("too large")
        || lower.contains("exceeds fixed maximum");

    match smtp_code {
        Some(530 | 535) => DeliveryErrorKind::ConfigError,
        Some(552) => {
            if looks_like_message_too_large {
                DeliveryErrorKind::ConfigError
            } else {
                // 552 (5.2.2 mailbox full / over quota) is transient and must not permanently suppress.
                DeliveryErrorKind::SoftBounce
            }
        }
        Some(554) => DeliveryErrorKind::PolicyBlock,
        Some(550 | 551 | 553) => {
            if looks_like_policy && !looks_like_recipient {
                DeliveryErrorKind::PolicyBlock
            } else if looks_like_recipient {
                DeliveryErrorKind::HardBounce
            } else {
                DeliveryErrorKind::PolicyBlock
            }
        }
        Some(500..=599) => {
            if looks_like_recipient && !looks_like_policy {
                DeliveryErrorKind::HardBounce
            } else {
                DeliveryErrorKind::PolicyBlock
            }
        }
        Some(400..=499) | None => DeliveryErrorKind::SoftBounce,
        Some(_) => DeliveryErrorKind::SoftBounce,
    }
}

fn map_smtp_error(err: lettre::transport::smtp::Error) -> SmtpDeliveryError {
    let code = err.status().map(u16::from);
    let message = err.to_string();
    let kind = if err.is_permanent() {
        classify_smtp_failure(code.or(Some(550)), &message)
    } else {
        classify_smtp_failure(code, &message)
    };
    SmtpDeliveryError {
        kind,
        smtp_code: code,
        message,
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

    let _guard = ActiveAuthSendGuard::acquire();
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

fn build_verification_code_message(
    profile: &ResolvedSenderProfile,
    to: &str,
    code: &str,
) -> anyhow::Result<lettre::Message> {
    let html_content = EMAIL_TEMPLATE.replace("{{VERIFICATION_CODE}}", code);
    let plain_content = EMAIL_PLAIN_TEMPLATE.replace("{{VERIFICATION_CODE}}", code);

    let mut builder = lettre::Message::builder()
        .from(Mailbox::new(
            Some(profile.from_name.clone()),
            profile.from_address.clone(),
        ))
        .to(Mailbox::new(None, to.parse()?))
        .subject(verification_code_subject(code));

    if let Some(reply_to) = &profile.reply_to_address {
        builder = builder.reply_to(Mailbox::new(None, reply_to.clone()));
    }

    Ok(builder.multipart(
        MultiPart::alternative()
            .singlepart(SinglePart::plain(plain_content))
            .singlepart(
                SinglePart::builder()
                    .header(ContentType::TEXT_HTML)
                    .header(ContentTransferEncoding::Base64)
                    .body(html_content),
            ),
    )?)
}

fn send_verification_code_blocking(cfg: &EmailConfig, to: &str, code: &str) -> anyhow::Result<()> {
    let profile = cfg
        .resolve_lane(EmailKind::Security)
        .map_err(|e| anyhow!("{}", e.message))?;
    let email_msg = build_verification_code_message(&profile, to, code)?;
    let mailer = build_smtp_transport(cfg).map_err(|e| anyhow!("{}", e.message))?;
    mailer.send(&email_msg)?;
    Ok(())
}

/// A plain-text email; the HTML part is generated from it when sending unless `html_body` is provided.
/// @since 261006
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEmail {
    pub subject: String,
    pub body: String,
}

/// Full outbox email payload supporting lane routing, custom HTML, and RFC 8058 one-click unsubscribe headers.
/// @since 261219
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxMailPayload {
    pub kind: EmailKind,
    pub subject: String,
    pub plain_body: String,
    pub html_body: Option<String>,
    pub list_unsubscribe_url: Option<ValidatedUnsubscribeUrl>,
}

/// Renders the default notification HTML card with properly escaped `<title>`, `<br>` body,
/// dark-mode-safe `alt="基米天堂"` logo badge, and dynamic footer based on `reply_to`.
/// @since 261219
pub fn render_general_notification_html(subject: &str, plain_body: &str) -> String {
    render_general_notification_html_with_reply_to(subject, plain_body, None)
}

/// [render_general_notification_html] with an optional `Reply-To` contact hint in the card footer.
/// @since 261221
pub fn render_general_notification_html_with_reply_to(
    subject: &str,
    plain_body: &str,
    reply_to: Option<&str>,
) -> String {
    let escaped_subject = askama_escape::escape(subject, askama_escape::Html).to_string();
    let escaped_body = askama_escape::escape(plain_body, askama_escape::Html)
        .to_string()
        .replace('\n', "<br>");
    let footer_note = match reply_to.map(str::trim).filter(|s| !s.is_empty()) {
        Some(addr) => {
            let escaped_addr = askama_escape::escape(addr, askama_escape::Html);
            format!("如有疑问可直接回复本邮件（{escaped_addr}），或前往 GitHub Discussions 反馈。")
        }
        None => "此为系统邮件，请勿回复。".to_string(),
    };
    EMAIL_NOTIFICATION_TEMPLATE
        .replace("{{SUBJECT}}", &escaped_subject)
        .replace("{{CONTENT}}", &escaped_body)
        .replace("{{FOOTER_NOTE}}", &footer_note)
}

/// Builds the MIME message for an outbox email using a resolved lane profile, attaching `Reply-To`
/// and RFC 8058 `List-Unsubscribe` / `List-Unsubscribe-Post` headers when applicable.
/// Rejects `List-Unsubscribe` on `security` and `transactional` lanes at construction time.
/// @since 261221
pub fn build_outbox_message_for_profile(
    profile: &ResolvedSenderProfile,
    to: &str,
    payload: &OutboxMailPayload,
) -> Result<lettre::Message, SmtpDeliveryError> {
    if payload.list_unsubscribe_url.is_some() && !payload.kind.allows_list_unsubscribe() {
        return Err(SmtpDeliveryError {
            kind: DeliveryErrorKind::ConfigError,
            smtp_code: None,
            message: format!(
                "lane `{}` must not carry List-Unsubscribe headers",
                payload.kind.as_str()
            ),
        });
    }

    let to_addr: Address = to.trim().parse().map_err(|e| SmtpDeliveryError {
        kind: DeliveryErrorKind::HardBounce,
        smtp_code: None,
        message: format!("invalid recipient address `{to}`: {e}"),
    })?;

    let html_content = match &payload.html_body {
        Some(custom) => custom.clone(),
        None => render_general_notification_html_with_reply_to(
            &payload.subject,
            &payload.plain_body,
            profile.reply_to_email.as_deref(),
        ),
    };

    let mut builder = lettre::Message::builder()
        .from(Mailbox::new(
            Some(profile.from_name.clone()),
            profile.from_address.clone(),
        ))
        .to(Mailbox::new(None, to_addr))
        .subject(payload.subject.as_str());

    if let Some(reply_to) = &profile.reply_to_address {
        builder = builder.reply_to(Mailbox::new(None, reply_to.clone()));
    }

    if let Some(unsub_url) = &payload.list_unsubscribe_url {
        builder = builder
            .header(ListUnsubscribeHeader(unsub_url.clone()))
            .header(ListUnsubscribePostHeader);
    }

    builder
        .multipart(
            MultiPart::alternative()
                .singlepart(SinglePart::plain(payload.plain_body.clone()))
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::TEXT_HTML)
                        .header(ContentTransferEncoding::Base64)
                        .body(html_content),
                ),
        )
        .map_err(|e| SmtpDeliveryError {
            kind: DeliveryErrorKind::ConfigError,
            smtp_code: None,
            message: format!("failed to build MIME message: {e}"),
        })
}

/// Sends an outbox payload synchronously using the lane's resolved identity & cached [SmtpTransport].
/// Call off the async runtime via `spawn_blocking`.
/// @since 261221
pub fn send_outbox_with_cache_blocking(
    cfg: &EmailConfig,
    cache: &SmtpTransportCache,
    to: &str,
    payload: &OutboxMailPayload,
) -> Result<(), SmtpDeliveryError> {
    // Always resolve & validate lane + MIME headers even when `cfg.disabled` is true so tests and
    // dry-run environments catch invalid lane configs immediately.
    let profile = cfg.resolve_lane(payload.kind)?;
    let email_msg = build_outbox_message_for_profile(&profile, to, payload)?;
    if cfg.disabled {
        return Ok(());
    }

    let mailer = cache.get_or_try_init(cfg)?;
    mailer.send(&email_msg).map_err(map_smtp_error)?;
    Ok(())
}

/// Blocks until the SMTP server accepts the transactional email or `SMTP_TIMEOUT` passes.
/// Call off the async runtime, e.g. with `spawn_blocking`.
pub fn send_notification_blocking(
    cfg: &EmailConfig,
    to: &str,
    email: &NotificationEmail,
) -> anyhow::Result<()> {
    let cache = SmtpTransportCache::new();
    let payload = OutboxMailPayload {
        kind: EmailKind::Transactional,
        subject: email.subject.clone(),
        plain_body: email.body.clone(),
        html_body: None,
        list_unsubscribe_url: None,
    };
    send_outbox_with_cache_blocking(cfg, &cache, to, &payload).map_err(|e| anyhow!("{e}"))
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
    use super::*;
    use std::fs;

    fn sample_cfg() -> EmailConfig {
        EmailConfig {
            disabled: false,
            host: "email.hachimi.world".into(),
            username: "noreply@hachimi.world".into(),
            password: "secret".into(),
            no_reply_email: "noreply@hachimi.world".into(),
            ..Default::default()
        }
    }

    #[test]
    fn puts_verification_code_at_front_of_subject() {
        let subject = verification_code_subject("482910");
        assert!(subject.starts_with("482910 "));
        assert!(subject.contains("基米天堂"));
    }

    #[test]
    fn general_notification_html_escapes_subject_includes_logo_alt_and_switches_footer_by_reply_to() {
        let html_no_reply =
            render_general_notification_html("你有 <2> 条新回复", "第一行\n<b>第二行</b>");
        let expected_title = format!(
            "<title>{}</title>",
            askama_escape::escape("你有 <2> 条新回复", askama_escape::Html)
        );
        let expected_body = format!(
            "第一行<br>{}",
            askama_escape::escape("<b>第二行</b>", askama_escape::Html)
        );
        assert!(html_no_reply.contains(&expected_title));
        assert!(!html_no_reply.contains("您的基米天堂验证码"));
        assert!(html_no_reply.contains(&expected_body));
        assert!(html_no_reply.contains("alt=\"基米天堂\""));
        assert!(html_no_reply.contains("linear-gradient(#FBF8F3,#FBF8F3)"));
        assert!(html_no_reply.contains("此为系统邮件，请勿回复。"));
        assert!(EMAIL_TEMPLATE.contains("alt=\"基米天堂\""));

        let html_with_support = render_general_notification_html_with_reply_to(
            "作品收到新评论",
            "正文",
            Some("support@hachimi.world"),
        );
        assert!(!html_with_support.contains("此为系统邮件，请勿回复。"));
        assert!(html_with_support.contains("support@hachimi.world"));
    }

    #[test]
    fn validated_unsubscribe_url_rejects_crlf_and_non_https_external() {
        assert!(ValidatedUnsubscribeUrl::parse("https://api.hachimi.world/email/unsubscribe?token=abc").is_ok());
        assert!(ValidatedUnsubscribeUrl::parse("http://localhost:8080/api/email/unsubscribe?token=abc").is_ok());
        assert!(ValidatedUnsubscribeUrl::parse("   ").is_err());
        assert!(ValidatedUnsubscribeUrl::parse("https://user:pass@api.hachimi.world/unsub").is_err());
        assert!(ValidatedUnsubscribeUrl::parse("ftp://api.hachimi.world/unsub").is_err());
        assert!(ValidatedUnsubscribeUrl::parse("http://evil.example.com/unsub").is_err());
        assert!(ValidatedUnsubscribeUrl::parse("https://api.hachimi.world/unsub\r\nBcc: victim@example.com").is_err());
        assert!(ValidatedUnsubscribeUrl::parse("https://api.hachimi.world/unsub> <https://evil.com").is_err());

        // Header parse / display roundtrip
        let parsed = ListUnsubscribeHeader::parse("<https://api.hachimi.world/email/unsubscribe?token=abc>").unwrap();
        assert_eq!(parsed.0.as_str(), "https://api.hachimi.world/email/unsubscribe?token=abc");
        assert!(ListUnsubscribeHeader::parse("<http://evil.example.com/unsub>").is_err());
        assert!(ListUnsubscribePostHeader::parse("List-Unsubscribe=One-Click").is_ok());
        assert!(ListUnsubscribePostHeader::parse("wrong").is_err());
    }

    #[test]
    fn multi_lane_resolves_sender_identity_and_reply_to() {
        let mut cfg = sample_cfg();
        cfg.lanes.transactional = EmailLaneCfg {
            from_email: Some("notifications@hachimi.world".into()),
            from_name: Some("基米天堂".into()),
            reply_to: Some("support@hachimi.world".into()),
        };
        cfg.lanes.activity_digest = EmailLaneCfg {
            from_email: Some("notifications@hachimi.world".into()),
            from_name: None, // defaults to "基米天堂通知"
            reply_to: Some("support@hachimi.world".into()),
        };
        cfg.lanes.campaign = EmailLaneCfg {
            from_email: Some("notifications@hachimi.world".into()),
            from_name: Some("基米天堂".into()),
            reply_to: Some("support@hachimi.world".into()),
        };

        cfg.validate().unwrap();

        let sec = cfg.resolve_lane(EmailKind::Security).unwrap();
        assert_eq!(sec.from_email, "noreply@hachimi.world");
        assert_eq!(sec.from_name, "基米天堂");
        assert_eq!(sec.reply_to_email, None);

        let digest = cfg.resolve_lane(EmailKind::ActivityDigest).unwrap();
        assert_eq!(digest.from_email, "notifications@hachimi.world");
        assert_eq!(digest.from_name, "基米天堂通知");
        assert_eq!(digest.reply_to_email.as_deref(), Some("support@hachimi.world"));

        let camp = cfg.resolve_lane(EmailKind::Campaign).unwrap();
        assert_eq!(camp.from_email, "notifications@hachimi.world");
        assert_eq!(camp.reply_to_email.as_deref(), Some("support@hachimi.world"));

        // Invalid email address on any lane fails fast at startup validation
        cfg.lanes.campaign.from_email = Some("not-an-email".into());
        assert!(cfg.validate().is_err());
        assert_eq!(
            cfg.resolve_lane(EmailKind::Campaign).unwrap_err().kind,
            DeliveryErrorKind::ConfigError
        );
        cfg.lanes.campaign.from_email = None;
        cfg.lanes.campaign.reply_to = Some("bad-reply-to".into());
        assert!(cfg.validate().is_err());
        assert_eq!(
            cfg.resolve_lane(EmailKind::Campaign).unwrap_err().kind,
            DeliveryErrorKind::ConfigError
        );

        // Stored label fallback, dispatch ranks, lane semantics & error Display formatting
        assert!(EmailKind::Security.dispatch_rank().as_i16() < EmailKind::Transactional.dispatch_rank().as_i16());
        assert!(EmailKind::Transactional.dispatch_rank().as_i16() < EmailKind::ActivityDigest.dispatch_rank().as_i16());
        assert!(EmailKind::ActivityDigest.dispatch_rank().as_i16() < EmailKind::Campaign.dispatch_rank().as_i16());
        assert!(EmailKind::Security.is_mandatory() && !EmailKind::Security.is_bulk());
        assert!(EmailKind::Transactional.is_mandatory() && !EmailKind::Transactional.is_bulk());
        assert!(EmailKind::ActivityDigest.is_bulk() && !EmailKind::ActivityDigest.is_mandatory());
        assert!(EmailKind::Campaign.is_bulk() && !EmailKind::Campaign.is_mandatory());
        assert_eq!(EmailKind::from_stored("unknown_future_kind"), EmailKind::Transactional);
        assert_eq!(EmailKind::sanitize_label("unknown_future_kind"), "other");
        let fmt_err = SmtpDeliveryError {
            kind: DeliveryErrorKind::PolicyBlock,
            smtp_code: Some(554),
            message: "blocked".into(),
        };
        assert_eq!(fmt_err.to_string(), "[policy_block] blocked");
    }

    #[test]
    fn build_verification_code_message_and_custom_html_outbox_message_work() {
        let mut cfg = sample_cfg();
        cfg.lanes.security.reply_to = Some("support@hachimi.world".into());
        let sec_profile = cfg.resolve_lane(EmailKind::Security).unwrap();
        let code_msg = build_verification_code_message(&sec_profile, "user@example.com", "654321").unwrap();
        let raw_code = String::from_utf8(code_msg.formatted()).unwrap();
        assert!(raw_code.contains("noreply@hachimi.world"));
        assert!(raw_code.contains("Reply-To: support@hachimi.world"));
        assert!(raw_code.contains("654321"));

        // Custom HTML body on outbox message bypasses the default card template
        let digest_profile = cfg.resolve_lane(EmailKind::ActivityDigest).unwrap();
        let digest_msg = build_outbox_message_for_profile(
            &digest_profile,
            "user@example.com",
            &OutboxMailPayload {
                kind: EmailKind::ActivityDigest,
                subject: "自定义汇总".into(),
                plain_body: "纯文本".into(),
                html_body: Some("<p>CustomDigestHtml</p>".into()),
                list_unsubscribe_url: None,
            },
        )
        .unwrap();
        let raw_digest = String::from_utf8(digest_msg.formatted()).unwrap();
        assert!(raw_digest.contains("multipart/alternative"));

        // ActiveAuthSendGuard tracks active direct OTP sends accurately
        assert!(!is_auth_send_active());
        {
            let _guard = ActiveAuthSendGuard::acquire();
            assert!(is_auth_send_active());
        }
        assert!(!is_auth_send_active());

        // Disabled config exercises send_notification_blocking validation path without network
        let mut disabled_cfg = sample_cfg();
        disabled_cfg.disabled = true;
        send_notification_blocking(
            &disabled_cfg,
            "user@example.com",
            &NotificationEmail { subject: "S".into(), body: "B".into() },
        )
        .unwrap();
    }

    #[test]
    fn build_outbox_message_includes_rfc8058_and_reply_to_and_forbids_unsub_on_security_or_transactional() {
        let mut cfg = sample_cfg();
        cfg.lanes.activity_digest = EmailLaneCfg {
            from_email: Some("notifications@hachimi.world".into()),
            from_name: None,
            reply_to: Some("support@hachimi.world".into()),
        };
        let digest_profile = cfg.resolve_lane(EmailKind::ActivityDigest).unwrap();
        let unsub =
            ValidatedUnsubscribeUrl::parse("https://api.hachimi.world/email/unsubscribe?token=v1.a.b")
                .unwrap();

        let msg = build_outbox_message_for_profile(
            &digest_profile,
            "listener@example.com",
            &OutboxMailPayload {
                kind: EmailKind::ActivityDigest,
                subject: "你收到 1 条新回复".into(),
                plain_body: "内容".into(),
                html_body: None,
                list_unsubscribe_url: Some(unsub.clone()),
            },
        )
        .unwrap();
        let raw = String::from_utf8(msg.formatted()).unwrap();
        assert!(raw.contains("notifications@hachimi.world"));
        assert!(raw.contains("Reply-To: support@hachimi.world"));
        assert!(raw.contains("List-Unsubscribe: <https://api.hachimi.world/email/unsubscribe?token=v1.a.b>"));
        assert!(raw.contains("List-Unsubscribe-Post: List-Unsubscribe=One-Click"));

        // Security & Transactional lanes strictly reject List-Unsubscribe headers
        for forbidden_kind in [EmailKind::Security, EmailKind::Transactional] {
            let prof = cfg.resolve_lane(forbidden_kind).unwrap();
            let err = build_outbox_message_for_profile(
                &prof,
                "listener@example.com",
                &OutboxMailPayload {
                    kind: forbidden_kind,
                    subject: "安全通知".into(),
                    plain_body: "内容".into(),
                    html_body: None,
                    list_unsubscribe_url: Some(unsub.clone()),
                },
            )
            .unwrap_err();
            assert_eq!(err.kind, DeliveryErrorKind::ConfigError);
        }
    }

    #[test]
    fn classify_smtp_failure_separates_hard_bounce_policy_and_soft_bounce() {
        assert_eq!(
            classify_smtp_failure(Some(550), "550 5.1.1 The email account that you tried to reach does not exist"),
            DeliveryErrorKind::HardBounce
        );
        assert_eq!(
            classify_smtp_failure(Some(550), "550 Mailbox not found / User unknown"),
            DeliveryErrorKind::HardBounce
        );
        assert_eq!(
            classify_smtp_failure(Some(550), "550 用户不存在"),
            DeliveryErrorKind::HardBounce
        );
        assert_eq!(
            classify_smtp_failure(Some(554), "554 DT:SPM 163 smtp8, rejected by anti-spam"),
            DeliveryErrorKind::PolicyBlock
        );
        assert_eq!(
            classify_smtp_failure(Some(550), "550 Mail content denied"),
            DeliveryErrorKind::PolicyBlock
        );
        // QQ/163 throttling or unrecognized Chinese 550 rejections must NOT permanently suppress the recipient
        assert_eq!(
            classify_smtp_failure(Some(550), "550 Connection frequency limited"),
            DeliveryErrorKind::PolicyBlock
        );
        assert_eq!(
            classify_smtp_failure(Some(550), "550 拒绝接收，请稍后再试"),
            DeliveryErrorKind::PolicyBlock
        );
        assert_eq!(
            classify_smtp_failure(Some(550), "550 5.7.1 Relaying denied"),
            DeliveryErrorKind::PolicyBlock
        );
        // 552 mailbox full is transient; 552 5.2.3 message size limit is config/payload error
        assert_eq!(
            classify_smtp_failure(Some(552), "552 5.2.2 Over quota / Mailbox full"),
            DeliveryErrorKind::SoftBounce
        );
        assert_eq!(
            classify_smtp_failure(Some(552), "552 5.2.3 Message size exceeds fixed maximum"),
            DeliveryErrorKind::ConfigError
        );
        assert_eq!(
            classify_smtp_failure(Some(535), "535 Authentication failed"),
            DeliveryErrorKind::ConfigError
        );
        assert_eq!(
            classify_smtp_failure(Some(421), "421 Too many connections, try later"),
            DeliveryErrorKind::SoftBounce
        );
        assert_eq!(
            classify_smtp_failure(None, "connection refused"),
            DeliveryErrorKind::SoftBounce
        );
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
        let content = fs::read_to_string("../../../.local/config.yaml").unwrap();
        let value = yaml_serde::from_str::<yaml_serde::Value>(content.as_str()).unwrap();
        let cfg: EmailConfig = yaml_serde::from_value(value["email"].clone()).unwrap();
        send_verification_code(&cfg, "mail@example.com", "114514").await.unwrap();
        send_notification_blocking(&cfg, "mail@example.com", &review_approved_email(1, "JM-1111", "哈基哈基2", "我不是神人", Some("非常好听"))).unwrap();
        send_notification_blocking(&cfg, "mail@example.com", &review_rejected_email("JM-1111", "哈基哈基", "我不是神人", "请修改标题")).unwrap();
    }
}
