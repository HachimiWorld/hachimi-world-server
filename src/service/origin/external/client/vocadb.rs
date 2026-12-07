use super::RatePacer;
use anyhow::Context;
use regex::Regex;
use reqwest::Client;
use serde::Deserialize;
use std::sync::LazyLock;
use std::time::Duration;

static BILIBILI_BV_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"BV[1-9A-HJ-NP-Za-km-z]{10}").unwrap());
static NICONICO_SM_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:sm|nm|so)\d+").unwrap());

pub struct VocaDbClient {
    http: Client,
    base_url: String,
    pacer: RatePacer,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbSongSearchResp {
    #[serde(default)]
    pub items: Vec<VocaDbSong>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbSong {
    pub id: i64,
    pub name: String,
    #[serde(rename = "defaultName", default)]
    pub default_name: Option<String>,
    #[serde(rename = "artistString", default)]
    pub artist_string: Option<String>,
    #[serde(rename = "publishDate", default)]
    pub publish_date: Option<String>,
    #[serde(rename = "songType", default)]
    pub song_type: Option<String>,
    #[serde(default)]
    pub names: Vec<VocaDbName>,
    #[serde(default)]
    pub artists: Vec<VocaDbSongArtist>,
    #[serde(default)]
    pub pvs: Vec<VocaDbPv>,
    #[serde(rename = "webLinks", default)]
    pub web_links: Vec<VocaDbWebLink>,
    /// @since 261208
    #[serde(rename = "lengthSeconds", default)]
    pub length_seconds: Option<i32>,
    /// The song this one derives from (a cover's original), or 0. @since 261208
    #[serde(rename = "originalVersionId", default)]
    pub original_version_id: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbName {
    pub language: String,
    pub value: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbSongArtist {
    #[serde(default)]
    pub categories: Option<String>,
    #[serde(default)]
    pub roles: Option<String>,
    #[serde(rename = "isSupport", default)]
    pub is_support: Option<bool>,
    pub name: String,
    #[serde(default)]
    pub artist: Option<VocaDbArtistRef>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbArtistRef {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbArtist {
    pub id: i64,
    pub name: String,
    #[serde(rename = "defaultName", default)]
    pub default_name: Option<String>,
    #[serde(default)]
    pub names: Vec<VocaDbName>,
    #[serde(rename = "webLinks", default)]
    pub web_links: Vec<VocaDbWebLink>,
    /// Such as "Producer", "Vocaloid" or "Circle". @since 261208
    #[serde(rename = "artistType", default)]
    pub artist_type: Option<String>,
    /// @since 261208
    #[serde(rename = "mainPicture", default)]
    pub main_picture: Option<VocaDbPicture>,
}

/// @since 261208
#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbPicture {
    #[serde(rename = "urlThumb", default)]
    pub url_thumb: Option<String>,
    #[serde(rename = "urlOriginal", default)]
    pub url_original: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbArtistSearchResp {
    #[serde(default)]
    pub items: Vec<VocaDbArtistSearchItem>,
}

/// An artist as VocaDB's search returns it.
#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbArtistSearchItem {
    pub id: i64,
    pub name: String,
    #[serde(rename = "defaultName", default)]
    pub default_name: Option<String>,
    /// Such as "Producer", "Vocaloid", "Circle" or "Vocalist".
    #[serde(rename = "artistType", default)]
    pub artist_type: Option<String>,
    /// The artist's other names, comma separated.
    #[serde(rename = "additionalNames", default)]
    pub additional_names: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbWebLink {
    pub url: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VocaDbPv {
    pub service: String,
    #[serde(rename = "pvId", default)]
    pub pv_id: String,
    #[serde(rename = "pvType", default)]
    pub pv_type: String,
    pub url: String,
    #[serde(default)]
    pub disabled: Option<bool>,
}

impl VocaDbClient {
    pub const DEFAULT_BASE_URL: &str = "https://vocadb.net/api";

    pub fn new(user_agent: &str, min_interval: Duration) -> anyhow::Result<Self> {
        Self::with_base_url(Self::DEFAULT_BASE_URL, user_agent, min_interval)
    }

    pub fn with_base_url(
        base_url: impl Into<String>,
        user_agent: &str,
        min_interval: Duration,
    ) -> anyhow::Result<Self> {
        let http = Client::builder()
            .user_agent(user_agent)
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            pacer: RatePacer::new(min_interval),
        })
    }

    pub async fn search_songs(&self, query: &str, limit: usize) -> anyhow::Result<Vec<VocaDbSong>> {
        self.pacer.wait().await;
        let url = format!("{}/songs", self.base_url);
        let resp = self
            .http
            .get(url)
            .query(&[
                ("query", query),
                ("fields", "Artists,PVs,Names,WebLinks"),
                ("maxResults", &limit.clamp(1, 25).to_string()),
                ("nameMatchMode", "Auto"),
                // Without a sort VocaDB orders by name, which buries the original under
                // look-alike titles. Exact names first, then the most rated.
                ("preferAccurateMatches", "true"),
                ("sort", "RatingScore"),
            ])
            .send()
            .await
            .context("VocaDB search request failed")?;
        if !resp.status().is_success() {
            anyhow::bail!("VocaDB search returned status {}", resp.status());
        }
        let body: VocaDbSongSearchResp = resp.json().await?;
        Ok(body.items)
    }

    pub async fn search_artists(&self, query: &str, limit: usize) -> anyhow::Result<Vec<VocaDbArtistSearchItem>> {
        self.pacer.wait().await;
        let url = format!("{}/artists", self.base_url);
        let resp = self
            .http
            .get(url)
            .query(&[
                ("query", query),
                ("fields", "AdditionalNames"),
                ("maxResults", &limit.clamp(1, 25).to_string()),
                ("nameMatchMode", "Auto"),
                ("preferAccurateMatches", "true"),
                ("sort", "FollowerCount"),
            ])
            .send()
            .await
            .context("VocaDB artist search request failed")?;
        if !resp.status().is_success() {
            anyhow::bail!("VocaDB artist search returned status {}", resp.status());
        }
        let body: VocaDbArtistSearchResp = resp.json().await?;
        Ok(body.items)
    }

    pub async fn get_song(&self, id: i64) -> anyhow::Result<Option<VocaDbSong>> {
        self.get_optional(&format!("{}/songs/{}?fields=Artists,PVs,Names,WebLinks", self.base_url, id))
            .await
    }

    pub async fn get_artist(&self, id: i64) -> anyhow::Result<Option<VocaDbArtist>> {
        self.get_optional(&format!("{}/artists/{}?fields=Names,WebLinks,MainPicture", self.base_url, id))
            .await
    }

    async fn get_optional<T: serde::de::DeserializeOwned>(&self, url: &str) -> anyhow::Result<Option<T>> {
        self.pacer.wait().await;
        let resp = self.http.get(url).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            anyhow::bail!("VocaDB GET {url} returned status {}", resp.status());
        }
        Ok(Some(resp.json().await?))
    }
}

pub fn extract_pv_metadata(pvs: &[VocaDbPv]) -> (Option<String>, Vec<(String, String)>) {
    let active: Vec<&VocaDbPv> = pvs.iter().filter(|p| !p.disabled.unwrap_or(false)).collect();
    let reference_url = active
        .iter()
        .find(|p| p.pv_type.eq_ignore_ascii_case("Original"))
        .or_else(|| active.first())
        .map(|p| p.url.clone());

    let mut ext_ids = Vec::new();
    for pv in &active {
        if pv.service.eq_ignore_ascii_case("NicoNicoDouga") {
            if let Some(m) = NICONICO_SM_REGEX
                .find(&pv.pv_id)
                .or_else(|| NICONICO_SM_REGEX.find(&pv.url))
            {
                ext_ids.push(("niconico_smid".to_string(), m.as_str().to_string()));
            }
        } else if pv.service.eq_ignore_ascii_case("Bilibili")
            && let Some(m) = BILIBILI_BV_REGEX
                .find(&pv.pv_id)
                .or_else(|| BILIBILI_BV_REGEX.find(&pv.url))
        {
            ext_ids.push(("bilibili_bvid".to_string(), m.as_str().to_string()));
        }
    }
    (reference_url, ext_ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_sm_and_bv_ids_from_pvs() {
        let pvs = vec![
            VocaDbPv {
                service: "NicoNicoDouga".to_string(),
                pv_id: "sm15630734".to_string(),
                pv_type: "Original".to_string(),
                url: "https://www.nicovideo.jp/watch/sm15630734".to_string(),
                disabled: Some(false),
            },
            VocaDbPv {
                service: "Bilibili".to_string(),
                pv_id: "BV1xx411c7mD".to_string(),
                pv_type: "Reprint".to_string(),
                url: "https://www.bilibili.com/video/BV1xx411c7mD".to_string(),
                disabled: Some(false),
            },
        ];
        let (ref_url, ext) = extract_pv_metadata(&pvs);
        assert_eq!(ref_url.as_deref(), Some("https://www.nicovideo.jp/watch/sm15630734"));
        assert!(ext.contains(&("niconico_smid".to_string(), "sm15630734".to_string())));
        assert!(ext.contains(&("bilibili_bvid".to_string(), "BV1xx411c7mD".to_string())));
    }
}
