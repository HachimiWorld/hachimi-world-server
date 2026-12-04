use super::RatePacer;
use anyhow::Context;
use reqwest::Client;
use serde::Deserialize;
use std::time::Duration;

pub struct MusicBrainzClient {
    http: Client,
    base_url: String,
    pacer: RatePacer,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MbRecordingSearchResp {
    #[serde(default)]
    pub recordings: Vec<MbRecording>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MbRecording {
    pub id: String,
    pub title: String,
    #[serde(rename = "first-release-date", default)]
    pub first_release_date: Option<String>,
    #[serde(rename = "artist-credit", default)]
    pub artist_credit: Vec<MbArtistCredit>,
    #[serde(default)]
    pub isrcs: Vec<String>,
    #[serde(default)]
    pub relations: Vec<MbRelation>,
    #[serde(default)]
    pub disambiguation: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MbArtistCredit {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub joinphrase: Option<String>,
    pub artist: MbArtistRef,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MbArtistRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MbRelation {
    #[serde(rename = "target-type", default)]
    pub target_type: Option<String>,
    #[serde(rename = "type", default)]
    pub rel_type: Option<String>,
    #[serde(default)]
    pub attributes: Vec<String>,
    #[serde(default)]
    pub begin: Option<String>,
    #[serde(default)]
    pub work: Option<MbWork>,
    #[serde(default)]
    pub url: Option<MbUrlResource>,
    #[serde(default)]
    pub artist: Option<MbArtistRef>,
    #[serde(default)]
    pub recording: Option<MbRecordingSummary>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MbRecordingSummary {
    pub id: String,
    pub title: String,
    #[serde(rename = "first-release-date", default)]
    pub first_release_date: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MbUrlResource {
    pub resource: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MbWork {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub iswcs: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<MbAlias>,
    #[serde(default)]
    pub relations: Vec<MbRelation>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MbArtist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<MbAlias>,
    #[serde(default)]
    pub relations: Vec<MbRelation>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MbAlias {
    pub name: String,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub primary: Option<bool>,
    #[serde(rename = "type", default)]
    pub alias_type: Option<String>,
}

impl MusicBrainzClient {
    pub const DEFAULT_BASE_URL: &str = "https://musicbrainz.org/ws/2";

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

    /// Runs a Lucene `query` against the recording index. MusicBrainz answers 503 when it is
    /// busy, which happens often enough that one retry after a short pause is worth it.
    pub async fn search_recordings(&self, query: &str, limit: usize) -> anyhow::Result<Vec<MbRecording>> {
        let url = format!("{}/recording", self.base_url);
        let limit = limit.clamp(1, 100).to_string();
        let mut retried = false;
        loop {
            self.pacer.wait().await;
            let resp = self
                .http
                .get(&url)
                .query(&[("query", query), ("limit", limit.as_str()), ("fmt", "json")])
                .send()
                .await
                .context("MusicBrainz search request failed")?;
            let status = resp.status();
            if status == reqwest::StatusCode::SERVICE_UNAVAILABLE && !retried {
                retried = true;
                tokio::time::sleep(Duration::from_millis(1500)).await;
                continue;
            }
            if !status.is_success() {
                anyhow::bail!("MusicBrainz search returned status {status}");
            }
            let body: MbRecordingSearchResp = resp.json().await?;
            return Ok(body.recordings);
        }
    }

    pub async fn get_recording(&self, mbid: &str) -> anyhow::Result<Option<MbRecording>> {
        self.get_optional(&format!(
            "{}/recording/{}?inc=artist-credits+work-rels+url-rels+isrcs&fmt=json",
            self.base_url,
            urlencoding::encode(mbid)
        ))
        .await
    }

    pub async fn get_work(&self, mbid: &str) -> anyhow::Result<Option<MbWork>> {
        self.get_optional(&format!(
            "{}/work/{}?inc=aliases+url-rels+artist-rels+recording-rels&fmt=json",
            self.base_url,
            urlencoding::encode(mbid)
        ))
        .await
    }

    /// Lists the recordings of a work with their URL relations (one page, at most 100). The work lookup's
    /// `recording-rels` carry no URLs, and on MusicBrainz the video and VocaDB links usually sit on recordings.
    pub async fn browse_recordings_by_work(&self, work_mbid: &str) -> anyhow::Result<Vec<MbRecording>> {
        let body: Option<MbRecordingSearchResp> = self
            .get_optional(&format!(
                "{}/recording?work={}&inc=url-rels&limit=100&fmt=json",
                self.base_url,
                urlencoding::encode(work_mbid)
            ))
            .await?;
        Ok(body.map(|b| b.recordings).unwrap_or_default())
    }

    pub async fn get_artist(&self, mbid: &str) -> anyhow::Result<Option<MbArtist>> {
        self.get_optional(&format!(
            "{}/artist/{}?inc=aliases+url-rels&fmt=json",
            self.base_url,
            urlencoding::encode(mbid)
        ))
        .await
    }

    async fn get_optional<T: serde::de::DeserializeOwned>(&self, url: &str) -> anyhow::Result<Option<T>> {
        self.pacer.wait().await;
        let resp = self.http.get(url).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            anyhow::bail!("MusicBrainz GET {url} returned status {}", resp.status());
        }
        Ok(Some(resp.json().await?))
    }
}

pub fn extract_wikidata_qid(relations: &[MbRelation]) -> Option<String> {
    for rel in relations {
        let Some(url) = rel.url.as_ref().map(|u| u.resource.as_str()) else {
            continue;
        };
        if !url.contains("wikidata.org/") {
            continue;
        }
        if let Some(last) = url.trim_end_matches('/').rsplit('/').next()
            && last.starts_with('Q')
            && last[1..].chars().all(|c| c.is_ascii_digit())
            && last.len() > 1
        {
            return Some(last.to_string());
        }
    }
    None
}

pub fn parse_release_year(date: Option<&str>) -> Option<i16> {
    let s = date?.trim();
    let prefix: String = s.chars().take(4).collect();
    if prefix.chars().count() < 4 {
        return None;
    }
    prefix.parse::<i16>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_recording_and_extracts_wikidata_qid() {
        let json = r#"{
            "id": "rec-1",
            "title": "千本桜",
            "first-release-date": "2011-09-17",
            "isrcs": ["JPVI01100001"],
            "artist-credit": [{"name": "黒うさP", "artist": {"id": "art-1", "name": "黒うさP"}}],
            "relations": [
                {"target-type": "work", "type": "performance", "work": {"id": "work-1", "title": "千本桜"}},
                {"target-type": "url", "type": "wikidata", "url": {"resource": "https://www.wikidata.org/wiki/Q11404954"}}
            ]
        }"#;
        let rec: MbRecording = serde_json::from_str(json).unwrap();
        assert_eq!(rec.id, "rec-1");
        assert_eq!(parse_release_year(rec.first_release_date.as_deref()), Some(2011));
        assert_eq!(parse_release_year(Some("２０１１-09")), None);
        assert_eq!(extract_wikidata_qid(&rec.relations).as_deref(), Some("Q11404954"));
    }
}
