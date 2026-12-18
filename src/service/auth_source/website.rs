//! Website-channel authentication & registration entry scenes (`website.*`).

use strum::{EnumString, IntoStaticStr};
use tracing::debug;

use super::{
    into_extra_json, AppAuthSourceExtra, AuthChannel, AuthChannelParser, AuthSourceSpec,
    ClientAuthSource,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumString, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum WebsiteAuthScene {
    SongPage,
    #[strum(to_string = "share", serialize = "invite")]
    Share,
    Home,
    Unknown,
}

impl WebsiteAuthScene {
    fn from_normalized(raw: &str) -> Self {
        if raw.is_empty() {
            return Self::Unknown;
        }
        raw.parse().unwrap_or_else(|_| {
            debug!(
                scene = raw,
                "Unrecognized website auth source scene; falling back to website.unknown"
            );
            Self::Unknown
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebsiteAuthSource {
    scene: WebsiteAuthScene,
    extra: Option<serde_json::Value>,
}

impl WebsiteAuthSource {
    pub fn parse(raw_scene: &str, extra: Option<&AppAuthSourceExtra>) -> Self {
        let scene = WebsiteAuthScene::from_normalized(raw_scene);
        Self {
            scene,
            extra: extra.and_then(|raw| sanitize_extra(scene, raw)),
        }
    }
}

impl AuthSourceSpec for WebsiteAuthSource {
    fn channel(&self) -> AuthChannel {
        AuthChannel::Website
    }

    fn scene(&self) -> &'static str {
        self.scene.into()
    }

    fn extra(&self) -> Option<serde_json::Value> {
        self.extra.clone()
    }
}

fn sanitize_extra(scene: WebsiteAuthScene, raw: &AppAuthSourceExtra) -> Option<serde_json::Value> {
    let mut sanitized = AppAuthSourceExtra {
        inviter_uid: raw.inviter_uid.filter(|id| id.0 > 0),
        ..Default::default()
    };

    match scene {
        WebsiteAuthScene::SongPage => {
            sanitized.song_id = raw.song_id.filter(|id| id.0 > 0);
        }
        WebsiteAuthScene::Share => {
            sanitized.song_id = raw.song_id.filter(|id| id.0 > 0);
            sanitized.playlist_id = raw.playlist_id.filter(|id| id.0 > 0);
            sanitized.moment_id = raw.moment_id.filter(|id| id.0 > 0);
            sanitized.post_id = raw.post_id.filter(|&id| id > 0);
            sanitized.profile_uid = raw.profile_uid.filter(|id| id.0 > 0);
        }
        WebsiteAuthScene::Home | WebsiteAuthScene::Unknown => {}
    }

    into_extra_json(sanitized)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WebsiteChannel;

impl AuthChannelParser for WebsiteChannel {
    fn prefix(&self) -> &'static str {
        "website."
    }

    fn parse_scene(&self, scene: &str, extra: Option<&AppAuthSourceExtra>) -> ClientAuthSource {
        WebsiteAuthSource::parse(scene, extra).into()
    }
}
