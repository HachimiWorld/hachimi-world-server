//! App-channel authentication & registration entry scenes (`app.*`).

use strum::{EnumString, IntoStaticStr};
use tracing::debug;

use super::{
    into_extra_json, AppAuthSourceExtra, AuthChannel, AuthChannelParser, AuthSourceSpec,
    ClientAuthSource,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumString, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum AppAuthScene {
    Topbar,
    Sidenav,
    MeGuest,
    NeedLogin,
    SongLike,
    Comment,
    MomentLike,
    MomentCompose,
    #[strum(to_string = "user_space", serialize = "follow")]
    UserSpace,
    Playlist,
    Report,
    #[strum(to_string = "share", serialize = "invite")]
    Share,
    TokenExpired,
    Unknown,
}

impl AppAuthScene {
    fn from_normalized(raw: &str) -> Self {
        if raw.is_empty() {
            return Self::Unknown;
        }
        raw.parse().unwrap_or_else(|_| {
            debug!(scene = raw, "Unrecognized app auth source scene; falling back to app.unknown");
            Self::Unknown
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppAuthSource {
    scene: AppAuthScene,
    extra: Option<serde_json::Value>,
}

impl AppAuthSource {
    pub fn parse(raw_scene: &str, extra: Option<&AppAuthSourceExtra>) -> Self {
        let scene = AppAuthScene::from_normalized(raw_scene);
        Self {
            scene,
            extra: extra.and_then(|raw| sanitize_extra(scene, raw)),
        }
    }

    pub fn unknown(extra: Option<&AppAuthSourceExtra>) -> Self {
        Self {
            scene: AppAuthScene::Unknown,
            extra: extra.and_then(|raw| sanitize_extra(AppAuthScene::Unknown, raw)),
        }
    }
}

impl AuthSourceSpec for AppAuthSource {
    fn channel(&self) -> AuthChannel {
        AuthChannel::App
    }

    fn scene(&self) -> &'static str {
        self.scene.into()
    }

    fn extra(&self) -> Option<serde_json::Value> {
        self.extra.clone()
    }
}

fn sanitize_extra(scene: AppAuthScene, raw: &AppAuthSourceExtra) -> Option<serde_json::Value> {
    let mut sanitized = AppAuthSourceExtra {
        inviter_uid: raw.inviter_uid.filter(|id| id.0 > 0),
        ..Default::default()
    };

    match scene {
        AppAuthScene::SongLike => {
            sanitized.song_id = raw.song_id.filter(|id| id.0 > 0);
        }
        AppAuthScene::Comment => {
            sanitized.song_id = raw.song_id.filter(|id| id.0 > 0);
            sanitized.moment_id = raw.moment_id.filter(|id| id.0 > 0);
            sanitized.post_id = raw.post_id.filter(|&id| id > 0);
        }
        AppAuthScene::MomentLike => {
            sanitized.moment_id = raw.moment_id.filter(|id| id.0 > 0);
        }
        AppAuthScene::UserSpace => {
            sanitized.profile_uid = raw.profile_uid.filter(|id| id.0 > 0);
        }
        AppAuthScene::Playlist => {
            sanitized.playlist_id = raw.playlist_id.filter(|id| id.0 > 0);
        }
        AppAuthScene::Report | AppAuthScene::Share => {
            sanitized.song_id = raw.song_id.filter(|id| id.0 > 0);
            sanitized.playlist_id = raw.playlist_id.filter(|id| id.0 > 0);
            sanitized.moment_id = raw.moment_id.filter(|id| id.0 > 0);
            sanitized.post_id = raw.post_id.filter(|&id| id > 0);
            sanitized.profile_uid = raw.profile_uid.filter(|id| id.0 > 0);
        }
        AppAuthScene::Topbar
        | AppAuthScene::Sidenav
        | AppAuthScene::MeGuest
        | AppAuthScene::NeedLogin
        | AppAuthScene::MomentCompose
        | AppAuthScene::TokenExpired
        | AppAuthScene::Unknown => {}
    }

    into_extra_json(sanitized)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AppChannel;

impl AuthChannelParser for AppChannel {
    fn prefix(&self) -> &'static str {
        "app."
    }

    fn parse_scene(&self, scene: &str, extra: Option<&AppAuthSourceExtra>) -> ClientAuthSource {
        AppAuthSource::parse(scene, extra).into()
    }
}
