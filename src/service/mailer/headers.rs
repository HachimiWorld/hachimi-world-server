use anyhow::{anyhow, bail};
use lettre::message::header::{Header, HeaderName, HeaderValue};
use std::error::Error as StdError;
use url::Url;

/// Validated HTTPS (or local test HTTP) URL safe to place inside RFC 8058 `List-Unsubscribe: <...>`.
/// Rejects CR/LF, angle brackets, whitespace, credentials, and non-HTTPS external schemes at construction.
/// @since 270102
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedUnsubscribeUrl(String);

impl ValidatedUnsubscribeUrl {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("List-Unsubscribe URL must not be empty");
        }
        if trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>'))
        {
            bail!("List-Unsubscribe URL contains forbidden header characters");
        }
        let parsed = Url::parse(trimmed).map_err(|e| anyhow!("invalid List-Unsubscribe URL: {e}"))?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            bail!("List-Unsubscribe URL must not contain credentials");
        }
        match parsed.scheme() {
            "https" => {}
            "http" => {
                let is_local = matches!(
                    parsed.host_str(),
                    Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
                );
                if !is_local {
                    bail!("List-Unsubscribe URL must use https for non-localhost hosts");
                }
            }
            other => bail!("unsupported List-Unsubscribe URL scheme: {other}"),
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone)]
pub(super) struct ListUnsubscribeHeader(pub(super) ValidatedUnsubscribeUrl);

impl Header for ListUnsubscribeHeader {
    fn name() -> HeaderName {
        HeaderName::new_from_ascii_str("List-Unsubscribe")
    }

    fn parse(s: &str) -> Result<Self, Box<dyn StdError + Send + Sync>> {
        let inner = s.trim().trim_start_matches('<').trim_end_matches('>');
        let validated = ValidatedUnsubscribeUrl::parse(inner)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
        Ok(Self(validated))
    }

    fn display(&self) -> HeaderValue {
        HeaderValue::new(Self::name(), format!("<{}>", self.0.as_str()))
    }
}

#[derive(Clone)]
pub(super) struct ListUnsubscribePostHeader;

impl Header for ListUnsubscribePostHeader {
    fn name() -> HeaderName {
        HeaderName::new_from_ascii_str("List-Unsubscribe-Post")
    }

    fn parse(s: &str) -> Result<Self, Box<dyn StdError + Send + Sync>> {
        if s.trim().eq_ignore_ascii_case("List-Unsubscribe=One-Click") {
            Ok(Self)
        } else {
            Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid List-Unsubscribe-Post value",
            )))
        }
    }

    fn display(&self) -> HeaderValue {
        HeaderValue::new(Self::name(), "List-Unsubscribe=One-Click".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validated_unsubscribe_url_rejects_crlf_and_non_https_external() {
        assert!(ValidatedUnsubscribeUrl::parse("https://api.hachimi.world/email/unsubscribe?token=abc").is_ok());
        assert!(ValidatedUnsubscribeUrl::parse("http://localhost:8080/api/email/unsubscribe?token=abc").is_ok());
        assert!(ValidatedUnsubscribeUrl::parse("   ").is_err());
        assert!(ValidatedUnsubscribeUrl::parse("https://user:pass@api.hachimi.world/unsub").is_err());
        assert!(ValidatedUnsubscribeUrl::parse("ftp://api.hachimi.world/unsub").is_err());
        assert!(ValidatedUnsubscribeUrl::parse("http://evil.example.com/unsub").is_err());
        assert!(ValidatedUnsubscribeUrl::parse("https://api.hachimi.world/unsub\r\nBcc: victim@example.com").is_err());
        assert!(ValidatedUnsubscribeUrl::parse("https://api.hachimi.world/unsub> <https://evil.com").is_err());

        // Header parse / display roundtrip
        let parsed = ListUnsubscribeHeader::parse("<https://api.hachimi.world/email/unsubscribe?token=abc>").unwrap();
        assert_eq!(parsed.0.as_str(), "https://api.hachimi.world/email/unsubscribe?token=abc");
        assert!(ListUnsubscribeHeader::parse("<http://evil.example.com/unsub>").is_err());
        assert!(ListUnsubscribePostHeader::parse("List-Unsubscribe=One-Click").is_ok());
        assert!(ListUnsubscribePostHeader::parse("wrong").is_err());
    }
}
