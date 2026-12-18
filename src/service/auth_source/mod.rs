//! Typed, low-cardinality authentication & registration entry-source attribution.
//!
//! Combines the producer-owned trait pattern of [`crate::service::song_play::PlaySourceSpec`]
//! with the `enum_dispatch` adapter pattern of [`crate::service::ugc`] and
//! [`crate::service::mention`]:
//! - **Open for extension**: downstream persistence ([`RegisterAttribution::from_spec`]) and funnel
//!   metrics accept any `&impl AuthSourceSpec`. Standalone future auth flows (e.g. OAuth callbacks
//!   or external account linking) can implement [`AuthSourceSpec`] in their own module without
//!   modifying [`ClientAuthSource`].
//! - **Closed inside each shared channel**: the shared `/auth/*` HTTP endpoints dispatch untrusted
//!   wire strings through [`ClientAuthChannel`] (`enum_dispatch` + `EnumIter`) into self-contained
//!   channel submodules (`app.rs`, `website.rs`, ...), and forward [`AuthSourceSpec`] via
//!   `#[enum_dispatch(AuthSourceSpec)]` on [`ClientAuthSource`].

pub mod app;
pub mod website;

pub use app::AppAuthSource;
pub use website::WebsiteAuthSource;

use enum_dispatch::enum_dispatch;
use serde::{Deserialize, Serialize};
use strum::{EnumIter, EnumString, IntoEnumIterator, IntoStaticStr};
use tracing::debug;

use crate::db::moment::MomentId;
use crate::db::playlist::PlaylistId;
use crate::db::song::SongId;
use crate::db::user::UserId;

/// Top-level channel registry used as the namespace prefix of `users.register_source` and auth
/// funnel metrics (`<channel>.<scene>`).
///
/// Centralized here so namespaces never collide across domains and downstream analytics have a
/// single source of truth for channel-level filtering (e.g. `LIKE 'app.%'`).
/// @since 261217
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthChannel {
    App,
    Website,
}

impl AuthChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Website => "website",
        }
    }
}

/// High-level authentication flow carried alongside auth step requests for server funnel metrics.
/// @since 261217
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumString, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum AuthFlow {
    Login,
    Register,
    #[strum(to_string = "reset_password", serialize = "forget_password")]
    ResetPassword,
    Unknown,
}

impl AuthFlow {
    pub fn from_client(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self::Unknown;
        };
        let normalized = raw.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return Self::Unknown;
        }
        normalized.parse().unwrap_or_else(|_| {
            debug!(flow = normalized.as_str(), "Unrecognized auth flow; falling back to unknown");
            Self::Unknown
        })
    }

    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Producer-owned authentication/registration source specification.
///
/// Mirrors [`crate::service::song_play::PlaySourceSpec`]: future standalone flows (e.g. OAuth
/// callbacks or third-party account linking) can implement this trait on their own strongly typed
/// struct without modifying [`ClientAuthSource`], while shared `/auth/*` channels forward through
/// [`ClientAuthSource`] via `enum_dispatch`.
/// @since 261217
#[enum_dispatch]
pub trait AuthSourceSpec {
    /// Top-level channel prefix (e.g. [`AuthChannel::App`], [`AuthChannel::Website`]).
    fn channel(&self) -> AuthChannel;

    /// Low-cardinality scene within the channel (e.g. `"topbar"`, `"song_like"`, `"song_page"`).
    /// Requiring `&'static str` prevents arbitrary dynamic strings from leaking into metrics or DB.
    fn scene(&self) -> &'static str;

    /// Optional low-cardinality structured JSONB context (non-empty JSON object or `None`).
    fn extra(&self) -> Option<serde_json::Value> {
        None
    }

    /// Fully qualified namespaced `<channel>.<scene>` written to `users.register_source` and
    /// exported as the `source` funnel metric label.
    fn source_type(&self) -> String {
        format!("{}.{}", self.channel().as_str(), self.scene())
    }
}

/// Persisted attribution columns derived from any [`AuthSourceSpec`].
/// @since 261217
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterAttribution {
    pub register_source: Option<String>,
    pub register_source_extra: Option<serde_json::Value>,
}

impl RegisterAttribution {
    /// Converts any producer-owned [`AuthSourceSpec`] into normalized database columns.
    pub fn from_spec<S: AuthSourceSpec>(source: &S) -> Self {
        Self {
            register_source: Some(source.source_type()),
            register_source_extra: normalize_auth_extra(source.extra()),
        }
    }
}

/// Bounded, low-cardinality context accepted on `/auth/register/email`.
///
/// Only whitelisted positive entity IDs permitted by the resolved channel scene (plus optional
/// positive `inviter_uid` for share/referral attribution) are retained; empty payloads normalize to
/// SQL `NULL`, and invalid IDs are silently dropped so referral metadata never blocks registration.
/// @since 261217
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AppAuthSourceExtra {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song_id: Option<SongId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist_id: Option<PlaylistId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moment_id: Option<MomentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_uid: Option<UserId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inviter_uid: Option<UserId>,
}

/// Only persists non-empty JSON objects; empty objects or non-objects normalize to SQL `NULL`.
pub fn normalize_auth_extra(extra: Option<serde_json::Value>) -> Option<serde_json::Value> {
    match extra {
        Some(serde_json::Value::Object(map)) if !map.is_empty() => {
            Some(serde_json::Value::Object(map))
        }
        _ => None,
    }
}

/// Serializes a sanitized [`AppAuthSourceExtra`], normalizing empty structs to `None`.
pub(crate) fn into_extra_json(sanitized: AppAuthSourceExtra) -> Option<serde_json::Value> {
    if sanitized == AppAuthSourceExtra::default() {
        return None;
    }
    normalize_auth_extra(serde_json::to_value(sanitized).ok())
}

/// Internal channel-prefix parser registry for shared `/auth/*` endpoints.
///
/// Adding a new shared channel means adding its submodule and listing it in [`ClientAuthChannel`]
/// and [`ClientAuthSource`]; [`EnumIter`] discovers prefixes automatically.
#[enum_dispatch]
pub(crate) trait AuthChannelParser {
    /// Channel prefix including trailing dot (e.g. `"website."`, `"app."`).
    fn prefix(&self) -> &'static str;

    /// Parses `scene` (already trimmed, lowercased, and stripped of [`Self::prefix`]).
    fn parse_scene(&self, scene: &str, extra: Option<&AppAuthSourceExtra>) -> ClientAuthSource;
}

#[enum_dispatch(AuthChannelParser)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter)]
enum ClientAuthChannel {
    Website(website::WebsiteChannel),
    App(app::AppChannel),
}

/// Anti-corruption dispatcher for the shared `/auth/*` HTTP endpoints.
///
/// Each variant wraps a self-contained channel source and forwards [`AuthSourceSpec`] via
/// `enum_dispatch`, avoiding hand-written match tables across channels.
/// @since 261217
#[enum_dispatch(AuthSourceSpec)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientAuthSource {
    App(app::AppAuthSource),
    Website(website::WebsiteAuthSource),
}

impl ClientAuthSource {
    /// Resolves untrusted wire parameters into a validated, low-cardinality [`ClientAuthSource`].
    pub fn from_request(source: Option<&str>, extra: Option<AppAuthSourceExtra>) -> Self {
        let Some(raw) = source.map(|s| s.trim().to_ascii_lowercase()) else {
            return AppAuthSource::unknown(extra.as_ref()).into();
        };

        for channel in ClientAuthChannel::iter() {
            if let Some(scene) = raw.strip_prefix(channel.prefix()) {
                return channel.parse_scene(scene, extra.as_ref());
            }
        }

        // Unprefixed short scenes from the app client (e.g. `"song_like"`, `"topbar"`) default to `app`.
        app::AppChannel.parse_scene(&raw, extra.as_ref())
    }

    /// Fallback source used by endpoints that do not accept a client `source` field.
    pub fn unknown() -> Self {
        AppAuthSource::unknown(None).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_app_and_website_scenes_with_safe_fallback() {
        let s1 = ClientAuthSource::from_request(Some("song_like"), None);
        assert_eq!(s1.channel(), AuthChannel::App);
        assert_eq!(s1.scene(), "song_like");
        assert_eq!(s1.source_type(), "app.song_like");

        let s2 = ClientAuthSource::from_request(Some("app.topbar"), None);
        assert_eq!(s2.source_type(), "app.topbar");

        let alias_follow = ClientAuthSource::from_request(Some("follow"), None);
        assert_eq!(alias_follow.scene(), "user_space");
        assert_eq!(alias_follow.source_type(), "app.user_space");

        let alias_invite = ClientAuthSource::from_request(Some("website.invite"), None);
        assert_eq!(alias_invite.scene(), "share");
        assert_eq!(alias_invite.source_type(), "website.share");

        let s3 = ClientAuthSource::from_request(Some("website.song_page"), None);
        assert_eq!(s3.channel(), AuthChannel::Website);
        assert_eq!(s3.scene(), "song_page");
        assert_eq!(s3.source_type(), "website.song_page");

        let s4 = ClientAuthSource::from_request(Some("website.future_campaign"), None);
        assert_eq!(s4.source_type(), "website.unknown");

        let s5 = ClientAuthSource::from_request(Some("arbitrary_user_input@qq.com"), None);
        assert_eq!(s5.source_type(), "app.unknown");

        let s6 = ClientAuthSource::from_request(None, None);
        assert_eq!(s6.source_type(), "app.unknown");
    }

    #[test]
    fn prunes_extra_fields_by_scene_and_preserves_positive_inviter_uid() {
        let song_like = ClientAuthSource::from_request(
            Some("song_like"),
            Some(AppAuthSourceExtra {
                song_id: Some(SongId(42)),
                moment_id: Some(MomentId(99)), // unrelated to song_like -> pruned
                inviter_uid: Some(UserId(7)),
                ..Default::default()
            }),
        );
        assert_eq!(
            song_like.extra(),
            Some(json!({ "song_id": 42, "inviter_uid": 7 }))
        );

        let negative_ids = ClientAuthSource::from_request(
            Some("song_like"),
            Some(AppAuthSourceExtra {
                song_id: Some(SongId(0)),
                inviter_uid: Some(UserId(-5)),
                ..Default::default()
            }),
        );
        assert_eq!(negative_ids.extra(), None);

        let topbar_with_inviter = ClientAuthSource::from_request(
            Some("topbar"),
            Some(AppAuthSourceExtra {
                song_id: Some(SongId(42)), // pruned for topbar
                inviter_uid: Some(UserId(108)),
                ..Default::default()
            }),
        );
        assert_eq!(
            topbar_with_inviter.extra(),
            Some(json!({ "inviter_uid": 108 }))
        );
    }

    #[test]
    fn parses_auth_flow_with_closed_fallback() {
        assert_eq!(AuthFlow::from_client(Some("REGISTER")), AuthFlow::Register);
        assert_eq!(AuthFlow::from_client(Some("login")), AuthFlow::Login);
        assert_eq!(
            AuthFlow::from_client(Some("forget_password")),
            AuthFlow::ResetPassword
        );
        assert_eq!(AuthFlow::ResetPassword.as_str(), "reset_password");
        assert_eq!(AuthFlow::from_client(Some("other")), AuthFlow::Unknown);
        assert_eq!(AuthFlow::from_client(None), AuthFlow::Unknown);
    }

    /// Demonstrates open-closed extensibility: an independent caller domain can implement
    /// [`AuthSourceSpec`] directly without adding a variant to [`ClientAuthSource`].
    #[test]
    fn standalone_producer_can_implement_auth_source_spec_without_touching_client_dispatcher() {
        struct CustomCampaignSource {
            campaign_id: &'static str,
        }

        impl AuthSourceSpec for CustomCampaignSource {
            fn channel(&self) -> AuthChannel {
                AuthChannel::Website
            }

            fn scene(&self) -> &'static str {
                "spring_campaign"
            }

            fn extra(&self) -> Option<serde_json::Value> {
                Some(json!({ "campaign_id": self.campaign_id }))
            }
        }

        let src = CustomCampaignSource {
            campaign_id: "2027_launch",
        };
        let attribution = RegisterAttribution::from_spec(&src);
        assert_eq!(
            attribution.register_source.as_deref(),
            Some("website.spring_campaign")
        );
        assert_eq!(
            attribution.register_source_extra,
            Some(json!({ "campaign_id": "2027_launch" }))
        );
    }
}
