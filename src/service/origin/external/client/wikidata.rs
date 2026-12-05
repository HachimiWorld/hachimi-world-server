use reqwest::Client;
use serde::Deserialize;
use std::collections::HashMap;
use std::time::Duration;

pub struct WikidataClient {
    http: Client,
    base_url: String,
}

#[derive(Debug, Clone)]
pub struct WikidataEntitySummary {
    pub qid: String,
    /// `(canonical_locale, value)`
    pub labels: Vec<(String, String)>,
    pub p18_filename: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WdEntitiesResp {
    #[serde(default)]
    entities: HashMap<String, WdEntity>,
}

#[derive(Debug, Deserialize)]
struct WdEntity {
    #[serde(default)]
    missing: Option<String>,
    #[serde(default)]
    labels: HashMap<String, WdLabel>,
    #[serde(default)]
    claims: HashMap<String, Vec<WdClaim>>,
}

#[derive(Debug, Deserialize)]
struct WdLabel {
    value: String,
}

#[derive(Debug, Deserialize)]
struct WdClaim {
    mainsnak: Option<WdSnak>,
}

#[derive(Debug, Deserialize)]
struct WdSnak {
    datavalue: Option<WdDataValue>,
}

#[derive(Debug, Deserialize)]
struct WdDataValue {
    value: serde_json::Value,
}

impl WikidataClient {
    pub const DEFAULT_BASE_URL: &str = "https://www.wikidata.org/w/api.php";

    pub fn new(user_agent: &str) -> anyhow::Result<Self> {
        Self::with_base_url(Self::DEFAULT_BASE_URL, user_agent)
    }

    pub fn with_base_url(base_url: impl Into<String>, user_agent: &str) -> anyhow::Result<Self> {
        let http = Client::builder()
            .user_agent(user_agent)
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into(),
        })
    }

    pub async fn fetch_entity(&self, qid: &str) -> anyhow::Result<Option<WikidataEntitySummary>> {
        let resp = self
            .http
            .get(&self.base_url)
            .query(&[
                ("action", "wbgetentities"),
                ("ids", qid),
                ("props", "claims|labels"),
                ("languages", "zh-cn|zh-hans|zh-hant|en|ja"),
                ("format", "json"),
            ])
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Wikidata returned status {}", resp.status());
        }
        let body: WdEntitiesResp = resp.json().await?;
        let Some(entity) = body.entities.get(qid) else {
            return Ok(None);
        };
        if entity.missing.is_some() {
            return Ok(None);
        }

        let mut labels = Vec::new();
        for (wd_lang, locale) in [
            ("zh-cn", "zh-CN"),
            ("zh-hans", "zh-Hans"),
            ("zh-hant", "zh-Hant"),
            ("en", "en"),
            ("ja", "ja"),
        ] {
            if let Some(l) = entity.labels.get(wd_lang) {
                labels.push((locale.to_string(), l.value.clone()));
            }
        }

        let p18_filename = entity
            .claims
            .get("P18")
            .and_then(|claims| claims.first())
            .and_then(|c| c.mainsnak.as_ref())
            .and_then(|s| s.datavalue.as_ref())
            .and_then(|dv| dv.value.as_str())
            .map(str::to_string);

        Ok(Some(WikidataEntitySummary {
            qid: qid.to_string(),
            labels,
            p18_filename,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wikidata_entity_claims_and_labels() {
        let json = r#"{
            "entities": {
                "Q11404954": {
                    "labels": {
                        "zh-cn": {"language": "zh-cn", "value": "米津玄师"},
                        "ja": {"language": "ja", "value": "米津玄師"}
                    },
                    "claims": {
                        "P18": [{
                            "mainsnak": {
                                "datavalue": {"value": "Kenshi Yonezu 2019.jpg"}
                            }
                        }]
                    }
                }
            }
        }"#;
        let parsed: WdEntitiesResp = serde_json::from_str(json).unwrap();
        let entity = parsed.entities.get("Q11404954").unwrap();
        assert_eq!(entity.labels.get("zh-cn").unwrap().value, "米津玄师");
        assert_eq!(
            entity.claims["P18"][0].mainsnak.as_ref().unwrap().datavalue.as_ref().unwrap().value.as_str(),
            Some("Kenshi Yonezu 2019.jpg")
        );
    }
}
