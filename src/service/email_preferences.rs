//! Shared user email subscription preferences, RFC 8058 stateless HMAC unsubscribe tokens,
//! and address-level hard-bounce suppression (#1771 community activity notifications & #1569 recall).
//!
//! Mandatory security and core transactional emails (verification codes, email-change security
//! notices, and song publishing/moderation outcomes) never consult this preference table and
//! cannot be disabled through unsubscribe links.

use crate::config::Config;
use crate::db::email_preference::{
    EmailAddressSuppression, EmailAddressSuppressionDao, EmailPreferenceEvent,
    EmailPreferenceEventDao, UserEmailPreference, UserEmailPreferenceDao,
};
use crate::db::user::{UserDao, UserId};
use crate::db::CrudDao;
use crate::service::mailer::ValidatedUnsubscribeUrl;
use anyhow::{bail, Context};
use chrono::{DateTime, Utc};
use enum_dispatch::enum_dispatch;
use metrics::counter;
use openssl::hash::MessageDigest;
use openssl::memcmp;
use openssl::pkey::PKey;
use openssl::sign::Signer;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::sync::Once;
use strum::{EnumIter, IntoEnumIterator};
use tracing::warn;

/// Unsubscribe tokens remain valid for 365 days from issuance.
pub const TOKEN_MAX_AGE_SECS: i64 = 365 * 24 * 3600;
/// Maximum byte length of an opaque attribution envelope (`ctx`) embedded in an unsubscribe token
/// and stored in `email_preference_events.context`.
pub const MAX_ATTRIBUTION_CONTEXT_LEN: usize = 128;
const MAX_CLOCK_SKEW_SECS: i64 = 300;
const TOKEN_VERSION_PREFIX: &str = "v1";

pub const REASON_HARD_BOUNCE: &str = "hard_bounce";
pub const REASON_SPAM_COMPLAINT: &str = "spam_complaint";
pub const REASON_DISPOSABLE_BLOCKED: &str = "disposable_blocked";

static SECRET_FALLBACK_WARN: Once = Once::new();

/// Optional fields under `email:` in `config.yaml` for unsubscribe signing, URLs, and outbox pacing.
/// @since 261219
#[derive(Debug, Clone, Deserialize)]
pub struct EmailDeliveryExtrasCfg {
    /// Dedicated HMAC secret (>= 32 random bytes recommended) so rotating `server.jwt_secret`
    /// never invalidates unsubscribe links in previously sent emails.
    #[serde(default)]
    pub unsubscribe_hmac_secret: Option<String>,
    /// Public API endpoint placed in RFC 8058 `List-Unsubscribe: <...?token=...>`.
    #[serde(default = "default_unsubscribe_api_url")]
    pub unsubscribe_api_url: String,
    /// Static web management page opened when a user visits the footer link or `GET /email/unsubscribe`.
    #[serde(default = "default_unsubscribe_page_url")]
    pub unsubscribe_page_url: String,
    /// Minimum delay in milliseconds between consecutive bulk/digest (`priority >= 20`) sends in one relay run.
    #[serde(default = "default_bulk_min_interval_ms")]
    pub bulk_min_interval_ms: u64,
}

fn default_unsubscribe_api_url() -> String {
    "https://api.hachimi.world/email/unsubscribe".to_string()
}

fn default_unsubscribe_page_url() -> String {
    "https://hachimi.world/account/unsubscribe/".to_string()
}

fn default_bulk_min_interval_ms() -> u64 {
    1500
}

impl Default for EmailDeliveryExtrasCfg {
    fn default() -> Self {
        Self {
            unsubscribe_hmac_secret: None,
            unsubscribe_api_url: default_unsubscribe_api_url(),
            unsubscribe_page_url: default_unsubscribe_page_url(),
            bulk_min_interval_ms: default_bulk_min_interval_ms(),
        }
    }
}

pub fn delivery_extras_cfg(config: &Config) -> anyhow::Result<EmailDeliveryExtrasCfg> {
    if config.get("email")?.is_some() {
        config.get_and_parse("email")
    } else {
        Ok(EmailDeliveryExtrasCfg::default())
    }
}

/// Resolves the HMAC signing key for unsubscribe tokens.
/// Uses `email.unsubscribe_hmac_secret` when configured; otherwise derives a domain-separated key
/// from `server.jwt_secret` so rolling deployments without config edits continue working safely.
pub fn resolve_unsubscribe_secret(config: &Config) -> anyhow::Result<Vec<u8>> {
    let extras = delivery_extras_cfg(config)?;
    if let Some(secret) = extras
        .unsubscribe_hmac_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(secret.as_bytes().to_vec());
    }

    SECRET_FALLBACK_WARN.call_once(|| {
        warn!(
            "email.unsubscribe_hmac_secret is not configured; deriving unsubscribe HMAC key from server.jwt_secret"
        );
    });
    let jwt_secret: String = config
        .get_and_parse("server.jwt_secret")
        .context("missing server.jwt_secret for fallback unsubscribe HMAC key")?;
    let mut hasher = Sha256::new();
    hasher.update(b"hachimi-email-unsubscribe-v1:");
    hasher.update(jwt_secret.as_bytes());
    Ok(hasher.finalize().to_vec())
}

/// Logical umbrella group of email preference categories (used for master switches and
/// one-click unsubscribe scopes on mixed emails, such as `activity_digest`).
/// @since 261231
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, EnumIter)]
pub enum EmailPreferenceGroup {
    /// All community interaction categories (comments, replies, `@` mentions, likes, new followers).
    ActivityDigest,
}

impl EmailPreferenceGroup {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ActivityDigest => "activity_digest",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::iter().find(|g| g.as_str() == raw)
    }

    /// Categories belonging to this group, discovered automatically via [EmailCategory::iter].
    pub fn categories(self) -> Vec<EmailCategory> {
        EmailCategory::iter()
            .filter(|c| c.group() == Some(self))
            .collect()
    }
}

/// Per-category preference adapter implemented by each notification category/module.
///
/// Mirrors [crate::service::ugc::UgcAdapter] and [crate::service::moment::attachment::AttachmentAdapter]:
/// each category declares its own key, optional umbrella group, default opt-in state, update parsing,
/// and API rendering. Adding a new category requires only adding an adapter and a variant on
/// [EmailCategory]; [EmailCategory::iter], [EmailCategory::parse], group membership, [UnsubscribeScope],
/// and HTTP endpoints discover it automatically.
/// @since 261231
#[enum_dispatch]
pub trait EmailPreferenceAdapter {
    /// Stable wire and storage key (e.g. `comment`, `reply`, `campaign`).
    fn name(&self) -> &'static str;

    /// Optional umbrella group this category belongs to (e.g. `activity_digest`).
    fn group(&self) -> Option<EmailPreferenceGroup>;

    /// Default opt-in state when the user has no persisted row for this category.
    fn default_enabled(&self) -> bool {
        true
    }

    /// Parses and validates an incoming update item for this category.
    /// Currently resolves a boolean toggle; future categories with richer per-module config can
    /// override this method without changing the shared endpoint handler.
    fn parse_update(&self, input: &EmailPreferenceItemInput) -> Result<bool, PreferenceUpdateError> {
        Ok(input.enabled)
    }

    /// Renders this category's resolved state as an API response item.
    fn to_item(&self, enabled: bool) -> EmailPreferenceItem {
        EmailPreferenceItem {
            category: self.name().to_string(),
            group: self.group().map(|g| g.as_str().to_string()),
            enabled,
        }
    }
}

/// Top-level comments on the user's works, moments, or posts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct CommentPref;
impl EmailPreferenceAdapter for CommentPref {
    fn name(&self) -> &'static str {
        "comment"
    }
    fn group(&self) -> Option<EmailPreferenceGroup> {
        Some(EmailPreferenceGroup::ActivityDigest)
    }
}

/// Direct replies to the user's comments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct ReplyPref;
impl EmailPreferenceAdapter for ReplyPref {
    fn name(&self) -> &'static str {
        "reply"
    }
    fn group(&self) -> Option<EmailPreferenceGroup> {
        Some(EmailPreferenceGroup::ActivityDigest)
    }
}

/// Inline `@` mentions in comments or moments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct MentionPref;
impl EmailPreferenceAdapter for MentionPref {
    fn name(&self) -> &'static str {
        "mention"
    }
    fn group(&self) -> Option<EmailPreferenceGroup> {
        Some(EmailPreferenceGroup::ActivityDigest)
    }
}

/// Received likes on works.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct LikePref;
impl EmailPreferenceAdapter for LikePref {
    fn name(&self) -> &'static str {
        "like"
    }
    fn group(&self) -> Option<EmailPreferenceGroup> {
        Some(EmailPreferenceGroup::ActivityDigest)
    }
}

/// New followers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct FollowPref;
impl EmailPreferenceAdapter for FollowPref {
    fn name(&self) -> &'static str {
        "follow"
    }
    fn group(&self) -> Option<EmailPreferenceGroup> {
        Some(EmailPreferenceGroup::ActivityDigest)
    }
}

/// Re-engagement / major update / curated community highlight emails (#1569).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct CampaignPref;
impl EmailPreferenceAdapter for CampaignPref {
    fn name(&self) -> &'static str {
        "campaign"
    }
    fn group(&self) -> Option<EmailPreferenceGroup> {
        None
    }
}

/// Extensible set of persisted user email preference categories (`user_email_preferences.category`).
///
/// Each variant carries its [EmailPreferenceAdapter] forwarded via `#[enum_dispatch]`, and
/// [EnumIter] lists every registered category in canonical API display order.
/// @since 261219
#[enum_dispatch(EmailPreferenceAdapter)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, EnumIter)]
pub enum EmailCategory {
    Comment(CommentPref),
    Reply(ReplyPref),
    Mention(MentionPref),
    Like(LikePref),
    Follow(FollowPref),
    Campaign(CampaignPref),
}

impl EmailCategory {
    pub const COMMENT: Self = Self::Comment(CommentPref);
    pub const REPLY: Self = Self::Reply(ReplyPref);
    pub const MENTION: Self = Self::Mention(MentionPref);
    pub const LIKE: Self = Self::Like(LikePref);
    pub const FOLLOW: Self = Self::Follow(FollowPref);
    pub const CAMPAIGN: Self = Self::Campaign(CampaignPref);

    pub fn as_str(self) -> &'static str {
        self.name()
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::iter().find(|c| c.name() == raw)
    }
}

/// Target scope embedded in an unsubscribe token (`c`).
///
/// Either an umbrella [EmailPreferenceGroup] (e.g. `activity_digest`, covering every category in
/// that group without touching unrelated categories like `campaign`) or a single [EmailCategory].
/// Serializes on the wire as a plain snake_case string (`"activity_digest"`, `"comment"`, etc.).
/// @since 261219
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnsubscribeScope {
    Group(EmailPreferenceGroup),
    Category(EmailCategory),
}

impl UnsubscribeScope {
    pub const ACTIVITY_DIGEST: Self = Self::Group(EmailPreferenceGroup::ActivityDigest);

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Group(group) => group.as_str(),
            Self::Category(category) => category.as_str(),
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        EmailPreferenceGroup::parse(raw)
            .map(Self::Group)
            .or_else(|| EmailCategory::parse(raw).map(Self::Category))
    }

    pub fn categories(self) -> Vec<EmailCategory> {
        match self {
            Self::Group(group) => group.categories(),
            Self::Category(category) => vec![category],
        }
    }
}

impl Serialize for UnsubscribeScope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for UnsubscribeScope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown unsubscribe scope `{raw}`")))
    }
}

/// Channel through which a preference transition was initiated (`email_preference_events.via`
/// and Prometheus metric label `method`).
/// @since 270102
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceUpdateVia {
    InApp,
    WebPage,
    OneClickPost,
}

impl PreferenceUpdateVia {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InApp => "in_app",
            Self::WebPage => "web_page",
            Self::OneClickPost => "one_click_post",
        }
    }
}

/// Single category entry in HTTP API responses.
/// Uses string keys (`category`, `group`) so adding future categories stays backwards-compatible
/// for OpenAPI (`oasdiff`) and released clients.
/// @since 261231
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EmailPreferenceItem {
    /// Stable category key (e.g. `comment`, `reply`, `mention`, `like`, `follow`, `campaign`).
    pub category: String,
    /// Optional umbrella group key (e.g. `activity_digest`).
    pub group: Option<String>,
    pub enabled: bool,
}

/// Resolved email subscription state returned by logged-in preference endpoints,
/// ordered by [EmailCategory::iter].
/// @since 261219
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EmailPreferencesResp {
    pub items: Vec<EmailPreferenceItem>,
}

/// Single category update entry in HTTP update requests (symmetric with [EmailPreferenceItem]).
/// Each entry is dispatched to its category's [EmailPreferenceAdapter::parse_update].
/// @since 261231
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EmailPreferenceItemInput {
    /// Stable category key (e.g. `comment`, `reply`, `mention`, `like`, `follow`, `campaign`).
    pub category: String,
    pub enabled: bool,
}

/// Partial update payload accepted by logged-in preference update endpoints.
/// Omitted categories remain unchanged.
/// @since 261219
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdateEmailPreferencesReq {
    pub items: Vec<EmailPreferenceItemInput>,
}

/// Validation failure returned when parsing incoming [EmailPreferenceItemInput] entries.
/// @since 261231
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PreferenceUpdateError {
    #[error("Unknown email preference category: {0}")]
    UnknownCategory(String),
    #[error("Invalid email preference value for `{category}`: {msg}")]
    InvalidValue { category: &'static str, msg: String },
}

/// Resolved email subscription state for one user (each category defaults to
/// [EmailPreferenceAdapter::default_enabled] when unconfigured).
/// @since 261219
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailPreferences {
    values: BTreeMap<EmailCategory, bool>,
}

impl Default for EmailPreferences {
    fn default() -> Self {
        let values = EmailCategory::iter()
            .map(|c| (c, c.default_enabled()))
            .collect();
        Self { values }
    }
}

impl EmailPreferences {
    pub fn get(&self, category: EmailCategory) -> bool {
        self.values
            .get(&category)
            .copied()
            .unwrap_or_else(|| category.default_enabled())
    }

    pub fn set(&mut self, category: EmailCategory, enabled: bool) {
        self.values.insert(category, enabled);
    }

    pub fn items(&self) -> Vec<EmailPreferenceItem> {
        EmailCategory::iter()
            .map(|category| category.to_item(self.get(category)))
            .collect()
    }

    pub fn to_resp(&self) -> EmailPreferencesResp {
        EmailPreferencesResp {
            items: self.items(),
        }
    }
}

/// Validated partial update patch mapping known [EmailCategory] keys to desired enabled states.
/// @since 261219
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmailPreferencesPatch {
    updates: BTreeMap<EmailCategory, bool>,
}

impl EmailPreferencesPatch {
    pub fn set(&mut self, category: EmailCategory, enabled: bool) {
        self.updates.insert(category, enabled);
    }

    /// Dispatches each wire update entry to its category's [EmailPreferenceAdapter::parse_update],
    /// rejecting unknown category keys loudly.
    /// @since 261231
    pub fn try_from_items(items: &[EmailPreferenceItemInput]) -> Result<Self, PreferenceUpdateError> {
        let mut patch = Self::default();
        for item in items {
            let Some(category) = EmailCategory::parse(&item.category) else {
                return Err(PreferenceUpdateError::UnknownCategory(item.category.clone()));
            };
            let enabled = category.parse_update(item)?;
            patch.set(category, enabled);
        }
        Ok(patch)
    }

    pub fn entries(&self) -> impl Iterator<Item = (EmailCategory, bool)> + '_ {
        self.updates.iter().map(|(&cat, &enabled)| (cat, enabled))
    }
}

/// Reads the user's current email preferences, defaulting unset categories to `true`.
/// @since 261219
pub async fn get_preferences(pool: &PgPool, user_id: UserId) -> sqlx::Result<EmailPreferences> {
    let rows = UserEmailPreferenceDao::list_by_user_id(pool, user_id).await?;
    let mut prefs = EmailPreferences::default();
    for row in rows {
        if let Some(cat) = EmailCategory::parse(&row.category) {
            prefs.set(cat, row.enabled);
        }
    }
    Ok(prefs)
}

/// Applies a partial preference update inside one transaction, atomically appending one
/// `email_preference_events` row per actual state transition (carrying any opaque `context`
/// envelope verbatim), and emits low-cardinality metrics. Returns the updated preferences.
/// @since 261219
pub async fn update_preferences(
    pool: &PgPool,
    user_id: UserId,
    patch: EmailPreferencesPatch,
    via: PreferenceUpdateVia,
    context: Option<&str>,
) -> sqlx::Result<EmailPreferences> {
    let now = Utc::now();
    let normalized_ctx = context.map(str::trim).filter(|s| !s.is_empty());
    let mut tx = pool.begin().await?;
    let existing_rows = UserEmailPreferenceDao::list_by_user_id(&mut *tx, user_id).await?;
    let mut current = EmailPreferences::default();
    for row in existing_rows {
        if let Some(cat) = EmailCategory::parse(&row.category) {
            current.set(cat, row.enabled);
        }
    }

    let mut transitions: Vec<(EmailCategory, bool)> = Vec::new();
    for (category, enabled) in patch.entries() {
        let before = current.get(category);
        UserEmailPreferenceDao::upsert(
            &mut *tx,
            &UserEmailPreference {
                user_id,
                category: category.as_str().to_string(),
                enabled,
                updated_at: now,
            },
        )
        .await?;
        current.set(category, enabled);
        if before != enabled {
            EmailPreferenceEventDao::insert(
                &mut *tx,
                user_id,
                category.as_str(),
                enabled,
                via.as_str(),
                normalized_ctx,
                now,
            )
            .await?;
            transitions.push((category, enabled));
        }
    }

    tx.commit().await?;

    for (category, enabled) in transitions {
        if enabled {
            counter!(
                "email_resubscribe_total",
                "category" => category.as_str(),
                "method" => via.as_str()
            )
            .increment(1);
        } else {
            counter!(
                "email_unsubscribe_total",
                "category" => category.as_str(),
                "method" => via.as_str()
            )
            .increment(1);
        }
    }

    Ok(current)
}

/// Lists recent preference transition events for a user (newest first).
/// @since 270102
pub async fn list_preference_events_by_user(
    pool: &PgPool,
    user_id: UserId,
    limit: i64,
) -> sqlx::Result<Vec<EmailPreferenceEvent>> {
    EmailPreferenceEventDao::list_by_user_id(pool, user_id, limit).await
}

/// Lists recent preference transition events tagged with an opaque caller `context` envelope
/// (newest first), allowing upstream domains (e.g. campaigns, digests) to query attribution
/// without coupling this module to their schema.
/// @since 270102
pub async fn list_preference_events_by_context(
    pool: &PgPool,
    context: &str,
    limit: i64,
) -> sqlx::Result<Vec<EmailPreferenceEvent>> {
    EmailPreferenceEventDao::list_by_context(pool, context, limit).await
}

/// Unsubscribes all categories covered by `scope` (`enabled = false`). Idempotent.
/// @since 261219
pub async fn unsubscribe_scope(
    pool: &PgPool,
    user_id: UserId,
    scope: UnsubscribeScope,
    via: PreferenceUpdateVia,
    context: Option<&str>,
) -> sqlx::Result<EmailPreferences> {
    let mut patch = EmailPreferencesPatch::default();
    for cat in scope.categories() {
        patch.set(cat, false);
    }
    update_preferences(pool, user_id, patch, via, context).await
}

// ─── Address-Level Hard Bounce Suppression ───────────────────────────

/// Canonical SHA-256 hex of `lower(btrim(email))` so suppression tables never store raw email PII.
/// @since 261219
pub fn email_address_sha256(email: &str) -> String {
    let normalized = email.trim().to_ascii_lowercase();
    hex::encode(Sha256::digest(normalized.as_bytes()))
}

/// First 16 hex chars (64 bits) of [email_address_sha256], embedded into unsubscribe tokens so
/// changing an account's email immediately invalidates tokens sitting in the old mailbox without
/// leaking raw email PII in URLs.
/// @since 261231
pub fn email_address_fingerprint(email: &str) -> String {
    email_address_sha256(email)[..16].to_string()
}

pub async fn is_address_suppressed(pool: &PgPool, email: &str) -> sqlx::Result<bool> {
    let hash = email_address_sha256(email);
    EmailAddressSuppressionDao::exists_by_hash(pool, &hash).await
}

/// Clears a `hard_bounce` suppression record when a mandatory email later delivers successfully
/// to the same address. Non-bounce suppressions (such as `spam_complaint`) are left untouched.
/// @since 261231
pub async fn clear_hard_bounce_suppression(pool: &PgPool, email: &str) -> sqlx::Result<bool> {
    let hash = email_address_sha256(email);
    EmailAddressSuppressionDao::delete_by_hash_and_reason(pool, &hash, REASON_HARD_BOUNCE).await
}

pub async fn record_address_suppression(
    pool: &PgPool,
    email: &str,
    reason: &str,
    last_smtp_code: Option<u16>,
    last_error: Option<&str>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let hash = email_address_sha256(email);
    EmailAddressSuppressionDao::upsert(
        pool,
        &EmailAddressSuppression {
            email_sha256: hash,
            reason: reason.to_string(),
            last_smtp_code: last_smtp_code.map(i32::from),
            last_error: last_error.map(|s| s.chars().take(500).collect()),
            first_suppressed_at: now,
            updated_at: now,
        },
    )
    .await
}

// ─── Stateless HMAC-SHA256 Unsubscribe Token ─────────────────────────

/// Compact signed payload inside `v1.<payload_b64url>.<hmac_b64url>`.
/// Never contains raw email addresses or PII; binds to the recipient's current email via `efp`.
/// `ctx` is an optional opaque attribution envelope supplied by the caller and echoed into
/// `email_preference_events.context` when the link triggers a preference change.
/// @since 261219
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsubscribeTokenClaims {
    pub u: UserId,
    pub c: UnsubscribeScope,
    /// First 16 hex chars of `SHA-256(lower(btrim(recipient_email)))` at signing time.
    /// @since 261231
    pub efp: String,
    /// Optional opaque attribution envelope (<= [MAX_ATTRIBUTION_CONTEXT_LEN] bytes, no control chars).
    /// @since 270102
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx: Option<String>,
    pub iat: i64,
}

/// Validates and trims an opaque caller attribution context before embedding it in a signed URL.
/// @since 270102
pub fn normalize_attribution_context(raw: Option<&str>) -> anyhow::Result<Option<String>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.len() > MAX_ATTRIBUTION_CONTEXT_LEN {
        bail!(
            "attribution context exceeds maximum length of {MAX_ATTRIBUTION_CONTEXT_LEN} bytes"
        );
    }
    if trimmed.chars().any(|c| c.is_control()) {
        bail!("attribution context must not contain control characters");
    }
    Ok(Some(trimmed.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UnsubscribeTokenError {
    #[error("invalid or expired unsubscribe token")]
    InvalidToken,
}

pub fn sign_unsubscribe_token(
    secret: &[u8],
    claims: &UnsubscribeTokenClaims,
) -> anyhow::Result<String> {
    let payload_json = serde_json::to_vec(claims)?;
    let payload_b64 = base64url_encode(&payload_json);
    let signing_input = format!("{TOKEN_VERSION_PREFIX}.{payload_b64}");
    let sig = hmac_sha256(secret, signing_input.as_bytes())?;
    let sig_b64 = base64url_encode(&sig);
    Ok(format!("{signing_input}.{sig_b64}"))
}

pub fn verify_unsubscribe_token(
    secret: &[u8],
    token: &str,
    now: DateTime<Utc>,
) -> Result<UnsubscribeTokenClaims, UnsubscribeTokenError> {
    let mut parts = token.trim().split('.');
    let (Some(version), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(UnsubscribeTokenError::InvalidToken);
    };
    if version != TOKEN_VERSION_PREFIX || payload_b64.is_empty() || sig_b64.is_empty() {
        return Err(UnsubscribeTokenError::InvalidToken);
    }

    let provided_sig =
        base64url_decode(sig_b64).ok_or(UnsubscribeTokenError::InvalidToken)?;
    let signing_input = format!("{version}.{payload_b64}");
    let expected_sig = hmac_sha256(secret, signing_input.as_bytes())
        .map_err(|_| UnsubscribeTokenError::InvalidToken)?;

    if provided_sig.len() != expected_sig.len() || !memcmp::eq(&provided_sig, &expected_sig) {
        return Err(UnsubscribeTokenError::InvalidToken);
    }

    let payload_bytes =
        base64url_decode(payload_b64).ok_or(UnsubscribeTokenError::InvalidToken)?;
    let claims: UnsubscribeTokenClaims = serde_json::from_slice(&payload_bytes)
        .map_err(|_| UnsubscribeTokenError::InvalidToken)?;

    let now_ts = now.timestamp();
    if claims.iat > now_ts + MAX_CLOCK_SKEW_SECS || now_ts - claims.iat > TOKEN_MAX_AGE_SECS {
        return Err(UnsubscribeTokenError::InvalidToken);
    }

    Ok(claims)
}

/// Verifies the stateless HMAC token signature/expiry AND checks that the token's email
/// fingerprint (`efp`) still matches the user's current account email in PostgreSQL.
/// Rejects links sitting in an old mailbox once the user has changed their email address.
/// @since 261231
pub async fn verify_unsubscribe_token_for_user(
    pool: &PgPool,
    secret: &[u8],
    token: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Result<UnsubscribeTokenClaims, UnsubscribeTokenError>> {
    let Ok(claims) = verify_unsubscribe_token(secret, token, now) else {
        return Ok(Err(UnsubscribeTokenError::InvalidToken));
    };
    let Some(user) = UserDao::get_by_id(pool, claims.u).await? else {
        return Ok(Err(UnsubscribeTokenError::InvalidToken));
    };
    let expected_efp = email_address_fingerprint(&user.email);
    if claims.efp.len() != expected_efp.len()
        || !memcmp::eq(claims.efp.as_bytes(), expected_efp.as_bytes())
    {
        return Ok(Err(UnsubscribeTokenError::InvalidToken));
    }
    Ok(Ok(claims))
}

/// Pair of URLs attached to an outgoing non-mandatory email:
/// - `one_click_api_url`: placed in `List-Unsubscribe` MIME header (`POST` by mail clients);
/// - `web_page_url`: placed in the visible email footer (`GET` in browser).
/// @since 261219
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedUnsubscribeLinks {
    pub token: String,
    pub one_click_api_url: ValidatedUnsubscribeUrl,
    pub web_page_url: String,
}

pub fn append_token_query(base_url: &str, token: &str) -> String {
    let encoded = urlencoding::encode(token);
    if base_url.contains('?') {
        let sep = if base_url.ends_with('?') || base_url.ends_with('&') {
            ""
        } else {
            "&"
        };
        format!("{base_url}{sep}token={encoded}")
    } else {
        format!("{base_url}?token={encoded}")
    }
}

pub fn build_unsubscribe_links(
    config: &Config,
    user_id: UserId,
    recipient_email: &str,
    scope: UnsubscribeScope,
    attribution_context: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<SignedUnsubscribeLinks> {
    let extras = delivery_extras_cfg(config)?;
    let secret = resolve_unsubscribe_secret(config)?;
    let ctx = normalize_attribution_context(attribution_context)?;
    let token = sign_unsubscribe_token(
        &secret,
        &UnsubscribeTokenClaims {
            u: user_id,
            c: scope,
            efp: email_address_fingerprint(recipient_email),
            ctx,
            iat: now.timestamp(),
        },
    )?;
    let one_click_raw = append_token_query(&extras.unsubscribe_api_url, &token);
    let one_click_api_url = ValidatedUnsubscribeUrl::parse(&one_click_raw)?;
    let web_page_url = append_token_query(&extras.unsubscribe_page_url, &token);
    Ok(SignedUnsubscribeLinks {
        token,
        one_click_api_url,
        web_page_url,
    })
}

fn hmac_sha256(secret: &[u8], data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let pkey = PKey::hmac(secret)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &pkey)?;
    signer.update(data)?;
    Ok(signer.sign_to_vec()?)
}

fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match chunks.remainder() {
        [b0] => {
            let n = (*b0 as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        }
        [b0, b1] => {
            let n = ((*b0 as u32) << 16) | ((*b1 as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        _ => {}
    }
    out
}

fn base64url_val(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some((b - b'A') as u32),
        b'a'..=b'z' => Some((b - b'a' + 26) as u32),
        b'0'..=b'9' => Some((b - b'0' + 52) as u32),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut chunks = bytes.chunks_exact(4);
    for chunk in &mut chunks {
        let v0 = base64url_val(chunk[0])?;
        let v1 = base64url_val(chunk[1])?;
        let v2 = base64url_val(chunk[2])?;
        let v3 = base64url_val(chunk[3])?;
        let n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
    }
    match chunks.remainder() {
        [c0, c1] => {
            let v0 = base64url_val(*c0)?;
            let v1 = base64url_val(*c1)?;
            if (v1 & 0x0f) != 0 {
                return None;
            }
            let n = (v0 << 18) | (v1 << 12);
            out.push(((n >> 16) & 0xff) as u8);
        }
        [c0, c1, c2] => {
            let v0 = base64url_val(*c0)?;
            let v1 = base64url_val(*c1)?;
            let v2 = base64url_val(*c2)?;
            if (v2 & 0x03) != 0 {
                return None;
            }
            let n = (v0 << 18) | (v1 << 12) | (v2 << 6);
            out.push(((n >> 16) & 0xff) as u8);
            out.push(((n >> 8) & 0xff) as u8);
        }
        [] => {}
        _ => return None,
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn base64url_roundtrips_all_padding_lengths_and_rejects_noncanonical_bits() {
        for len in 0..=32 {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let encoded = base64url_encode(&data);
            assert!(!encoded.contains('=') && !encoded.contains('+') && !encoded.contains('/'));
            assert_eq!(base64url_decode(&encoded).as_deref(), Some(data.as_slice()));
        }
        assert!(base64url_decode("a").is_none());
        assert!(base64url_decode("ab==").is_none());
    }

    #[test]
    fn token_signs_verifies_and_rejects_tampering_wrong_key_or_expiry() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let now = Utc::now();
        let claims = UnsubscribeTokenClaims {
            u: UserId(100042),
            c: UnsubscribeScope::ACTIVITY_DIGEST,
            efp: email_address_fingerprint("alice@qq.com"),
            ctx: Some("opaque:digest-42".into()),
            iat: now.timestamp(),
        };

        let token = sign_unsubscribe_token(secret, &claims).unwrap();
        assert!(token.starts_with("v1."));
        let verified = verify_unsubscribe_token(secret, &token, now).unwrap();
        assert_eq!(verified, claims);

        // Wrong secret fails
        assert_eq!(
            verify_unsubscribe_token(b"different-secret-key-0123456789", &token, now),
            Err(UnsubscribeTokenError::InvalidToken)
        );

        // Tampered payload fails
        let mut tampered = token.clone();
        tampered.replace_range(4..5, if &token[4..5] == "A" { "B" } else { "A" });
        assert_eq!(
            verify_unsubscribe_token(secret, &tampered, now),
            Err(UnsubscribeTokenError::InvalidToken)
        );

        // Still valid at 364 days, expired after 366 days
        assert!(verify_unsubscribe_token(secret, &token, now + Duration::days(364)).is_ok());
        assert_eq!(
            verify_unsubscribe_token(secret, &token, now + Duration::days(366)),
            Err(UnsubscribeTokenError::InvalidToken)
        );

        // Far-future issued-at rejected
        assert_eq!(
            verify_unsubscribe_token(secret, &token, now - Duration::minutes(10)),
            Err(UnsubscribeTokenError::InvalidToken)
        );
    }

    #[test]
    fn email_address_sha256_normalizes_case_and_whitespace() {
        assert_eq!(
            email_address_sha256("  Alice@QQ.COM \n"),
            email_address_sha256("alice@qq.com")
        );
        let fp = email_address_fingerprint("  Alice@QQ.COM \n");
        assert_eq!(fp.len(), 16);
        assert_eq!(fp, email_address_fingerprint("alice@qq.com"));
        assert_ne!(fp, email_address_fingerprint("bob@qq.com"));
    }

    #[test]
    fn every_category_and_group_parses_back_without_name_collision() {
        let categories: Vec<EmailCategory> = EmailCategory::iter().collect();
        assert!(!categories.is_empty());
        for cat in &categories {
            assert_eq!(EmailCategory::parse(cat.as_str()), Some(*cat));
            assert_eq!(
                UnsubscribeScope::parse(cat.as_str()),
                Some(UnsubscribeScope::Category(*cat))
            );
            assert!(
                EmailPreferenceGroup::parse(cat.as_str()).is_none(),
                "category `{}` must not collide with any preference group name",
                cat.as_str()
            );
        }

        for group in EmailPreferenceGroup::iter() {
            assert_eq!(EmailPreferenceGroup::parse(group.as_str()), Some(group));
            assert_eq!(
                UnsubscribeScope::parse(group.as_str()),
                Some(UnsubscribeScope::Group(group))
            );
            assert!(
                EmailCategory::parse(group.as_str()).is_none(),
                "group `{}` must not collide with any category name",
                group.as_str()
            );
            assert!(
                !group.categories().is_empty(),
                "group `{}` must contain at least one category",
                group.as_str()
            );
        }

        // Scope wire roundtrip preserves compact snake_case strings and rejects unknown values
        let scope_json = serde_json::to_string(&UnsubscribeScope::ACTIVITY_DIGEST).unwrap();
        assert_eq!(scope_json, "\"activity_digest\"");
        assert_eq!(
            serde_json::from_str::<UnsubscribeScope>(&scope_json).unwrap(),
            UnsubscribeScope::ACTIVITY_DIGEST
        );
        assert!(serde_json::from_str::<UnsubscribeScope>("\"unknown_scope\"").is_err());

        // PreferenceUpdateVia labels
        assert_eq!(PreferenceUpdateVia::InApp.as_str(), "in_app");
        assert_eq!(PreferenceUpdateVia::WebPage.as_str(), "web_page");
        assert_eq!(PreferenceUpdateVia::OneClickPost.as_str(), "one_click_post");
    }

    #[test]
    fn normalize_attribution_context_trims_and_enforces_envelope_bounds() {
        assert_eq!(normalize_attribution_context(None).unwrap(), None);
        assert_eq!(normalize_attribution_context(Some("   ")).unwrap(), None);
        assert_eq!(
            normalize_attribution_context(Some("  campaign:42 ")).unwrap().as_deref(),
            Some("campaign:42")
        );
        assert!(normalize_attribution_context(Some("bad\nctx")).is_err());
        let too_long = "a".repeat(MAX_ATTRIBUTION_CONTEXT_LEN + 1);
        assert!(normalize_attribution_context(Some(&too_long)).is_err());
    }

    #[test]
    fn patch_from_items_dispatches_via_adapters_and_rejects_unknown_category() {
        let patch = EmailPreferencesPatch::try_from_items(&[
            EmailPreferenceItemInput { category: "comment".into(), enabled: false },
            EmailPreferenceItemInput { category: "like".into(), enabled: false },
            EmailPreferenceItemInput { category: "comment".into(), enabled: true },
        ])
        .unwrap();
        let entries: Vec<_> = patch.entries().collect();
        assert_eq!(
            entries,
            vec![(EmailCategory::COMMENT, true), (EmailCategory::LIKE, false)]
        );

        let err = EmailPreferencesPatch::try_from_items(&[
            EmailPreferenceItemInput { category: "nonexistent".into(), enabled: false },
        ])
        .unwrap_err();
        assert_eq!(err, PreferenceUpdateError::UnknownCategory("nonexistent".into()));
    }

    #[test]
    fn append_token_query_handles_existing_query_and_separators() {
        assert_eq!(
            append_token_query("https://hachimi.world/account/unsubscribe/", "v1.a+b"),
            "https://hachimi.world/account/unsubscribe/?token=v1.a%2Bb"
        );
        assert_eq!(
            append_token_query("https://hachimi.world/account/unsubscribe/?lang=zh", "tok"),
            "https://hachimi.world/account/unsubscribe/?lang=zh&token=tok"
        );
        assert_eq!(
            append_token_query("https://hachimi.world/account/unsubscribe/?", "tok"),
            "https://hachimi.world/account/unsubscribe/?token=tok"
        );
        assert_eq!(
            append_token_query("https://hachimi.world/account/unsubscribe/?lang=zh&", "tok"),
            "https://hachimi.world/account/unsubscribe/?lang=zh&token=tok"
        );
    }

    #[test]
    fn resolve_unsubscribe_secret_falls_back_to_jwt_secret_and_handles_missing_email_section() {
        let cfg_fallback = Config::parse_by_str("server:\n  jwt_secret: my-jwt-secret\n").unwrap();
        let extras = delivery_extras_cfg(&cfg_fallback).unwrap();
        assert_eq!(extras.bulk_min_interval_ms, 1500);
        assert_eq!(extras.unsubscribe_api_url, "https://api.hachimi.world/email/unsubscribe");
        let secret = resolve_unsubscribe_secret(&cfg_fallback).unwrap();
        assert_eq!(secret.len(), 32);

        let cfg_explicit = Config::parse_by_str(
            "server:\n  jwt_secret: my-jwt-secret\nemail:\n  unsubscribe_hmac_secret: explicit-secret-key\n",
        )
        .unwrap();
        assert_eq!(
            resolve_unsubscribe_secret(&cfg_explicit).unwrap(),
            b"explicit-secret-key".to_vec()
        );
    }

    #[test]
    fn verify_unsubscribe_token_rejects_malformed_inputs_and_noncanonical_base64() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let now = Utc::now();
        for bad in [
            "",
            "v1.onlytwo",
            "v1.a.b.c",
            "v2.abc.def",
            "v1..def",
            "v1.abc.",
            "v1.abc.!!!",
            "v1.AB.AB", // non-canonical trailing bits in 2-char remainder
            "v1.ABC.ABC", // non-canonical trailing bits in 3-char remainder
        ] {
            assert_eq!(
                verify_unsubscribe_token(secret, bad, now),
                Err(UnsubscribeTokenError::InvalidToken),
                "expected invalid token for `{bad}`"
            );
        }
        // Valid HMAC over non-JSON payload is rejected
        let not_json_b64 = base64url_encode(b"not-json");
        let sig_b64 = base64url_encode(&hmac_sha256(secret, format!("v1.{not_json_b64}").as_bytes()).unwrap());
        assert_eq!(
            verify_unsubscribe_token(secret, &format!("v1.{not_json_b64}.{sig_b64}"), now),
            Err(UnsubscribeTokenError::InvalidToken)
        );
    }
}
