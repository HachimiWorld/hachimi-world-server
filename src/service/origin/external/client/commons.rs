use bytes::Bytes;
use reqwest::Client;
use serde::Deserialize;
use std::collections::HashMap;
use std::time::Duration;

const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// Width of the thumbnail asked for. Avatars are scaled to 256 px; 500 is one of Wikimedia's standard
/// thumbnail widths, which are cached, while originals can be tens of megabytes.
const THUMB_WIDTH: &str = "500";
/// The only `extmetadata` fields read.
const EXTMETADATA_FIELDS: &str = "LicenseShortName|UsageTerms|Artist|Credit";

pub struct WikimediaCommonsClient {
    http: Client,
    base_url: String,
}

#[derive(Debug, Clone)]
pub struct CommonsImageInfo {
    /// A thumbnail [`THUMB_WIDTH`] wide when Commons made one, else the original.
    pub url: String,
    pub license_short_name: Option<String>,
    pub usage_terms: Option<String>,
    pub artist: Option<String>,
    pub credit: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CommonsResp {
    query: Option<CommonsQuery>,
}

#[derive(Debug, Deserialize)]
struct CommonsQuery {
    #[serde(default)]
    pages: HashMap<String, CommonsPage>,
}

#[derive(Debug, Deserialize)]
struct CommonsPage {
    #[serde(default)]
    imageinfo: Vec<CommonsImageInfoRaw>,
}

#[derive(Debug, Deserialize)]
struct CommonsImageInfoRaw {
    url: String,
    #[serde(default)]
    thumburl: Option<String>,
    #[serde(default)]
    extmetadata: HashMap<String, CommonsMetaField>,
}

#[derive(Debug, Deserialize)]
struct CommonsMetaField {
    /// Mostly a string, but not always: `CommonsMetadataExtension` is a number. Any JSON is accepted and
    /// only strings are read.
    #[serde(default)]
    value: serde_json::Value,
}

impl WikimediaCommonsClient {
    pub const DEFAULT_BASE_URL: &str = "https://commons.wikimedia.org/w/api.php";

    pub fn new(user_agent: &str) -> anyhow::Result<Self> {
        Self::with_base_url(Self::DEFAULT_BASE_URL, user_agent)
    }

    pub fn with_base_url(base_url: impl Into<String>, user_agent: &str) -> anyhow::Result<Self> {
        let http = Client::builder()
            .user_agent(user_agent)
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into(),
        })
    }

    pub async fn fetch_image_info(&self, filename: &str) -> anyhow::Result<Option<CommonsImageInfo>> {
        let title = if filename.starts_with("File:") {
            filename.to_string()
        } else {
            format!("File:{filename}")
        };
        let resp = self
            .http
            .get(&self.base_url)
            .query(&[
                ("action", "query"),
                ("titles", &title),
                ("prop", "imageinfo"),
                ("iiprop", "url|extmetadata"),
                ("iiurlwidth", THUMB_WIDTH),
                ("iiextmetadatafilter", EXTMETADATA_FIELDS),
                ("format", "json"),
            ])
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Wikimedia Commons returned status {}", resp.status());
        }
        let body: CommonsResp = resp.json().await?;
        let Some(page) = body.query.and_then(|q| q.pages.into_values().next()) else {
            return Ok(None);
        };
        let Some(info) = page.imageinfo.into_iter().next() else {
            return Ok(None);
        };
        let get_meta = |k: &str| {
            info.extmetadata
                .get(k)
                .and_then(|f| f.value.as_str())
                .map(|v| strip_basic_html(v).trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Ok(Some(CommonsImageInfo {
            url: info.thumburl.clone().unwrap_or_else(|| info.url.clone()),
            license_short_name: get_meta("LicenseShortName"),
            usage_terms: get_meta("UsageTerms"),
            artist: get_meta("Artist"),
            credit: get_meta("Credit"),
        }))
    }

    pub async fn download_image(&self, url: &str) -> anyhow::Result<Bytes> {
        let resp = self.http.get(url).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("Image download returned status {}", resp.status());
        }
        if let Some(len) = resp.content_length()
            && len > MAX_IMAGE_BYTES as u64
        {
            anyhow::bail!("Remote image too large: {len} bytes");
        }
        let bytes = resp.bytes().await?;
        if bytes.len() > MAX_IMAGE_BYTES {
            anyhow::bail!("Remote image exceeds max size");
        }
        Ok(bytes)
    }
}

fn strip_basic_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commons_extmetadata_and_strips_html() {
        // As Commons answers: `CommonsMetadataExtension` is a number, the other values strings.
        let json = r#"{
            "query": {
                "pages": {
                    "123": {
                        "imageinfo": [{
                            "url": "https://upload.wikimedia.org/example.jpg",
                            "thumburl": "https://upload.wikimedia.org/thumb/example.jpg/500px-example.jpg",
                            "extmetadata": {
                                "CommonsMetadataExtension": {"value": 1.2, "source": "extension", "hidden": ""},
                                "LicenseShortName": {"value": "CC BY-SA 4.0"},
                                "Artist": {"value": "<a href=\"https://example.com\">Jane Doe</a>"}
                            }
                        }]
                    }
                }
            }
        }"#;
        let parsed: CommonsResp = serde_json::from_str(json).unwrap();
        let page = parsed.query.unwrap().pages.into_values().next().unwrap();
        let info = &page.imageinfo[0];
        assert_eq!(info.extmetadata["LicenseShortName"].value.as_str(), Some("CC BY-SA 4.0"));
        assert_eq!(info.extmetadata["CommonsMetadataExtension"].value.as_str(), None);
        assert_eq!(
            strip_basic_html(info.extmetadata["Artist"].value.as_str().unwrap()),
            "Jane Doe"
        );
        assert!(info.thumburl.as_deref().unwrap().contains("500px"));
    }
}
