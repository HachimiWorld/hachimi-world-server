//! Typed, low-cardinality authentication & registration entry-source attribution.
//!
//! Modeled after [`crate::service::song_play::PlaySourceSpec`]:
//! - Wire payloads stay schema-evolvable (`Option<String>` + optional bounded struct) so newer
//!   clients or external referral links never fail deserialization on older servers during a
//!   rolling deploy, and malformed referral fields never block user registration.
//! - Anti-corruption parsing locks [`AuthSourceSpec::scene`] and [`AuthSourceSpec::source_label`]
//!   to `&'static str`, making high-cardinality Prometheus label leaks impossible at compile time.
//! - Scene-aware sanitization retains only positive entity IDs valid for the resolved scene (plus
//!   optional positive `inviter_uid` for referral attribution) and normalizes empty extras to
//!   `None` (SQL `NULL`).

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::db::moment::MomentId;
use crate::db::playlist::PlaylistId;
use crate::db::song::SongId;
use crate::db::user::UserId;

/// Top-level channel registry used as the namespace prefix of `users.register_source` and auth
/// funnel metrics (`<channel>.<scene>`).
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthFlow {
    Login,
    Register,
    ResetPassword,
    Unknown,
}

impl AuthFlow {
    pub fn from_client(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self::Unknown;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "login" => Self::Login,
            "register" => Self::Register,
            "reset_password" | "forget_password" => Self::ResetPassword,
            "" | "unknown" => Self::Unknown,
            other => {
                debug!(flow = other, "Unrecognized auth flow; falling back to unknown");
                Self::Unknown
            }
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Register => "register",
            Self::ResetPassword => "reset_password",
            Self::Unknown => "unknown",
        }
    }
}

/// Producer-owned authentication/registration source specification.
///
/// Mirrors [`crate::service::song_play::PlaySourceSpec`] so future channels (e.g. OAuth callbacks
/// or VRChat account linking) can define their own strongly typed source structs without coupling
/// core user persistence to upstream route schemas.
/// @since 261217
pub trait AuthSourceSpec {
    /// Top-level channel prefix (e.g. [`AuthChannel::App`], [`AuthChannel::Website`]).
    fn channel(&self) -> AuthChannel;

    /// Low-cardinality scene within the channel (e.g. `"topbar"`, `"song_like"`, `"song_page"`).
    /// Requiring `&'static str` prevents arbitrary dynamic strings from leaking into metrics or DB.
    fn scene(&self) -> &'static str;

    /// Pre-formatted `<channel>.<scene>` static label suitable for zero-allocation metric tags.
    fn source_label(&self) -> &'static str;

    /// Optional low-cardinality structured JSONB context (non-empty JSON object or `None`).
    fn extra(&self) -> Option<serde_json::Value> {
        None
    }

    /// Fully qualified namespaced `register_source` written to `users.register_source`.
    fn source_type(&self) -> String {
        self.source_label().to_owned()
    }
}

/// Bounded, low-cardinality context accepted on `/auth/register/email`.
///
/// Only whitelisted positive entity IDs belonging to the resolved `source` scene (plus optional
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

/// Whitelisted authentication entry scenes across `app.*` and `website.*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResolvedAuthScene {
    AppTopBar,
    AppSideNav,
    AppMeGuest,
    AppNeedLogin,
    AppSongLike,
    AppComment,
    AppMomentLike,
    AppMomentCompose,
    AppUserSpace,
    AppPlaylist,
    AppReport,
    AppShare,
    AppTokenExpired,
    AppUnknown,
    WebsiteSongPage,
    WebsiteShare,
    WebsiteHome,
    WebsiteUnknown,
}

impl ResolvedAuthScene {
    pub fn from_client(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self::AppUnknown;
        };
        let normalized = raw.trim().to_ascii_lowercase();
        if let Some(web_scene) = normalized.strip_prefix("website.") {
            return match web_scene {
                "song_page" => Self::WebsiteSongPage,
                "share" | "invite" => Self::WebsiteShare,
                "home" => Self::WebsiteHome,
                "" | "unknown" => Self::WebsiteUnknown,
                other => {
                    debug!(
                        scene = other,
                        "Unrecognized website auth source scene; falling back to website.unknown"
                    );
                    Self::WebsiteUnknown
                }
            };
        }

        let app_scene = normalized.strip_prefix("app.").unwrap_or(&normalized);
        match app_scene {
            "topbar" => Self::AppTopBar,
            "sidenav" => Self::AppSideNav,
            "me_guest" => Self::AppMeGuest,
            "need_login" => Self::AppNeedLogin,
            "song_like" => Self::AppSongLike,
            "comment" => Self::AppComment,
            "moment_like" => Self::AppMomentLike,
            "moment_compose" => Self::AppMomentCompose,
            "user_space" | "follow" => Self::AppUserSpace,
            "playlist" => Self::AppPlaylist,
            "report" => Self::AppReport,
            "share" | "invite" => Self::AppShare,
            "token_expired" => Self::AppTokenExpired,
            "" | "unknown" => Self::AppUnknown,
            other => {
                debug!(
                    scene = other,
                    "Unrecognized app auth source scene; falling back to app.unknown"
                );
                Self::AppUnknown
            }
        }
    }

    pub const fn channel(self) -> AuthChannel {
        match self {
            Self::WebsiteSongPage
            | Self::WebsiteShare
            | Self::WebsiteHome
            | Self::WebsiteUnknown => AuthChannel::Website,
            _ => AuthChannel::App,
        }
    }

    pub const fn scene(self) -> &'static str {
        match self {
            Self::AppTopBar => "topbar",
            Self::AppSideNav => "sidenav",
            Self::AppMeGuest => "me_guest",
            Self::AppNeedLogin => "need_login",
            Self::AppSongLike => "song_like",
            Self::AppComment => "comment",
            Self::AppMomentLike => "moment_like",
            Self::AppMomentCompose => "moment_compose",
            Self::AppUserSpace => "user_space",
            Self::AppPlaylist => "playlist",
            Self::AppReport => "report",
            Self::AppShare => "share",
            Self::AppTokenExpired => "token_expired",
            Self::AppUnknown => "unknown",
            Self::WebsiteSongPage => "song_page",
            Self::WebsiteShare => "share",
            Self::WebsiteHome => "home",
            Self::WebsiteUnknown => "unknown",
        }
    }

    pub const fn source_label(self) -> &'static str {
        match self {
            Self::AppTopBar => "app.topbar",
            Self::AppSideNav => "app.sidenav",
            Self::AppMeGuest => "app.me_guest",
            Self::AppNeedLogin => "app.need_login",
            Self::AppSongLike => "app.song_like",
            Self::AppComment => "app.comment",
            Self::AppMomentLike => "app.moment_like",
            Self::AppMomentCompose => "app.moment_compose",
            Self::AppUserSpace => "app.user_space",
            Self::AppPlaylist => "app.playlist",
            Self::AppReport => "app.report",
            Self::AppShare => "app.share",
            Self::AppTokenExpired => "app.token_expired",
            Self::AppUnknown => "app.unknown",
            Self::WebsiteSongPage => "website.song_page",
            Self::WebsiteShare => "website.share",
            Self::WebsiteHome => "website.home",
            Self::WebsiteUnknown => "website.unknown",
        }
    }
}

/// Anti-corruption layer adapter turning untrusted `/auth/*` wire parameters into a validated
/// [`AuthSourceSpec`].
/// @since 261217
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientAuthSource {
    resolved: ResolvedAuthScene,
    extra: Option<serde_json::Value>,
}

impl ClientAuthSource {
    pub fn from_request(source: Option<&str>, extra: Option<AppAuthSourceExtra>) -> Self {
        let resolved = ResolvedAuthScene::from_client(source);
        let extra = extra.and_then(|raw| sanitize_extra_for_scene(resolved, raw));
        Self { resolved, extra }
    }
}

impl AuthSourceSpec for ClientAuthSource {
    fn channel(&self) -> AuthChannel {
        self.resolved.channel()
    }

    fn scene(&self) -> &'static str {
        self.resolved.scene()
    }

    fn source_label(&self) -> &'static str {
        self.resolved.source_label()
    }

    fn extra(&self) -> Option<serde_json::Value> {
        self.extra.clone()
    }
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

/// Retains only positive entity IDs permitted for `scene` (plus positive `inviter_uid` across all
/// scenes) and returns `None` when empty.
fn sanitize_extra_for_scene(
    scene: ResolvedAuthScene,
    raw: AppAuthSourceExtra,
) -> Option<serde_json::Value> {
    let mut sanitized = AppAuthSourceExtra {
        inviter_uid: raw.inviter_uid.filter(|id| id.0 > 0),
        ..Default::default()
    };

    match scene {
        ResolvedAuthScene::AppSongLike | ResolvedAuthScene::WebsiteSongPage => {
            sanitized.song_id = raw.song_id.filter(|id| id.0 > 0);
        }
        ResolvedAuthScene::AppComment => {
            sanitized.song_id = raw.song_id.filter(|id| id.0 > 0);
            sanitized.moment_id = raw.moment_id.filter(|id| id.0 > 0);
            sanitized.post_id = raw.post_id.filter(|&id| id > 0);
        }
        ResolvedAuthScene::AppMomentLike => {
            sanitized.moment_id = raw.moment_id.filter(|id| id.0 > 0);
        }
        ResolvedAuthScene::AppUserSpace => {
            sanitized.profile_uid = raw.profile_uid.filter(|id| id.0 > 0);
        }
        ResolvedAuthScene::AppPlaylist => {
            sanitized.playlist_id = raw.playlist_id.filter(|id| id.0 > 0);
        }
        ResolvedAuthScene::AppReport
        | ResolvedAuthScene::AppShare
        | ResolvedAuthScene::WebsiteShare => {
            sanitized.song_id = raw.song_id.filter(|id| id.0 > 0);
            sanitized.playlist_id = raw.playlist_id.filter(|id| id.0 > 0);
            sanitized.moment_id = raw.moment_id.filter(|id| id.0 > 0);
            sanitized.post_id = raw.post_id.filter(|&id| id > 0);
            sanitized.profile_uid = raw.profile_uid.filter(|id| id.0 > 0);
        }
        ResolvedAuthScene::AppTopBar
        | ResolvedAuthScene::AppSideNav
        | ResolvedAuthScene::AppMeGuest
        | ResolvedAuthScene::AppNeedLogin
        | ResolvedAuthScene::AppMomentCompose
        | ResolvedAuthScene::AppTokenExpired
        | ResolvedAuthScene::AppUnknown
        | ResolvedAuthScene::WebsiteHome
        | ResolvedAuthScene::WebsiteUnknown => {}
    }

    if sanitized == AppAuthSourceExtra::default() {
        return None;
    }
    normalize_auth_extra(serde_json::to_value(sanitized).ok())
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
        assert_eq!(s1.source_label(), "app.song_like");

        let s2 = ClientAuthSource::from_request(Some("app.topbar"), None);
        assert_eq!(s2.source_label(), "app.topbar");

        let s3 = ClientAuthSource::from_request(Some("website.song_page"), None);
        assert_eq!(s3.channel(), AuthChannel::Website);
        assert_eq!(s3.scene(), "song_page");
        assert_eq!(s3.source_label(), "website.song_page");

        let s4 = ClientAuthSource::from_request(Some("website.future_campaign"), None);
        assert_eq!(s4.source_label(), "website.unknown");

        let s5 = ClientAuthSource::from_request(Some("arbitrary_user_input@qq.com"), None);
        assert_eq!(s5.source_label(), "app.unknown");

        let s6 = ClientAuthSource::from_request(None, None);
        assert_eq!(s6.source_label(), "app.unknown");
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
        assert_eq!(AuthFlow::from_client(Some("other")), AuthFlow::Unknown);
        assert_eq!(AuthFlow::from_client(None), AuthFlow::Unknown);
    }
}
