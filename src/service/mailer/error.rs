use std::error::Error as StdError;
use strum::IntoStaticStr;

/// Classification of SMTP delivery failures so permanent 5xx user-unknown bounces stop immediately
/// without damaging shared MTA IP reputation.
/// @since 270102
#[derive(Debug, Clone, Copy, PartialEq, Eq, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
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
        self.into()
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
/// @since 270102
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

pub(super) fn map_smtp_error(err: lettre::transport::smtp::Error) -> SmtpDeliveryError {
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

#[cfg(test)]
mod tests {
    use super::*;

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

        let fmt_err = SmtpDeliveryError {
            kind: DeliveryErrorKind::PolicyBlock,
            smtp_code: Some(554),
            message: "blocked".into(),
        };
        assert_eq!(fmt_err.to_string(), "[policy_block] blocked");
    }
}
