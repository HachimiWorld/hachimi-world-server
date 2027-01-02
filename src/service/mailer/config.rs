use crate::db::email_outbox::DispatchRank;
use crate::service::mailer::error::{DeliveryErrorKind, SmtpDeliveryError};
use anyhow::anyhow;
use lettre::Address;
use serde::{Deserialize, Serialize};
use strum::{EnumIter, EnumString, IntoEnumIterator, IntoStaticStr};

/// Closed classification of outgoing emails, determining queue dispatch rank, sender identity
/// (`From` / `Reply-To`), retry policy, and low-cardinality metric labels.
/// @since 270102
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, EnumIter, EnumString,
    IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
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
    pub fn as_str(self) -> &'static str {
        self.into()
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
        raw.parse().unwrap_or(Self::Transactional)
    }

    pub fn sanitize_label(raw: &str) -> &'static str {
        raw.parse::<Self>().map(Self::as_str).unwrap_or("other")
    }
}

/// Per-lane sender identity override under `email.lanes.<kind>`.
/// @since 270102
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
/// @since 270102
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
    /// @since 270102
    #[serde(default)]
    pub lanes: EmailLanesCfg,
}

/// Validated sender identity resolved for a single [EmailKind].
/// @since 270102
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
    /// @since 270102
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
    /// @since 270102
    pub fn validate(&self) -> anyhow::Result<()> {
        for kind in EmailKind::iter() {
            self.resolve_lane(kind)
                .map_err(|e| anyhow!("invalid email configuration: {}", e.message))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        // Stored label fallback, dispatch ranks & lane semantics
        assert!(EmailKind::Security.dispatch_rank().as_i16() < EmailKind::Transactional.dispatch_rank().as_i16());
        assert!(EmailKind::Transactional.dispatch_rank().as_i16() < EmailKind::ActivityDigest.dispatch_rank().as_i16());
        assert!(EmailKind::ActivityDigest.dispatch_rank().as_i16() < EmailKind::Campaign.dispatch_rank().as_i16());
        assert!(EmailKind::Security.is_mandatory() && !EmailKind::Security.is_bulk());
        assert!(EmailKind::Transactional.is_mandatory() && !EmailKind::Transactional.is_bulk());
        assert!(EmailKind::ActivityDigest.is_bulk() && !EmailKind::ActivityDigest.is_mandatory());
        assert!(EmailKind::Campaign.is_bulk() && !EmailKind::Campaign.is_mandatory());
        assert_eq!(EmailKind::from_stored("unknown_future_kind"), EmailKind::Transactional);
        assert_eq!(EmailKind::sanitize_label("unknown_future_kind"), "other");
    }
}
