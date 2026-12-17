//! Low-cardinality parsing of client `User-Agent` headers.
//!
//! Hachimi World clients send `HachimiWorld-<platform>/<version> (...)` where `<platform>` is one
//! of `android`, `ios`, `jvm`, `wasm`, or `js`. Everything else is bucketed into `browser` (when
//! `Mozilla/` is present) or `other`.
//!
//! Only the closed [ClientPlatform] enum is safe for Prometheus labels. Parsed client versions are
//! normalized to `<major>.<minor>` (numeric components in `0..=999`) and stored only in PostgreSQL,
//! never as Prometheus labels, so spoofed UAs cannot explode metric cardinality.

/// Closed set of client platforms suitable for low-cardinality Prometheus labels and DB dimensions.
/// @since 261216
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientPlatform {
    Android,
    Ios,
    Jvm,
    Wasm,
    Js,
    Browser,
    Other,
}

impl ClientPlatform {
    pub const ALL: [ClientPlatform; 7] = [
        ClientPlatform::Android,
        ClientPlatform::Ios,
        ClientPlatform::Jvm,
        ClientPlatform::Wasm,
        ClientPlatform::Js,
        ClientPlatform::Browser,
        ClientPlatform::Other,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ClientPlatform::Android => "android",
            ClientPlatform::Ios => "ios",
            ClientPlatform::Jvm => "jvm",
            ClientPlatform::Wasm => "wasm",
            ClientPlatform::Js => "js",
            ClientPlatform::Browser => "browser",
            ClientPlatform::Other => "other",
        }
    }
}

/// Parsed low-cardinality client metadata from a `User-Agent` header.
/// @since 261216
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub platform: ClientPlatform,
    /// Normalized `<major>.<minor>` for `HachimiWorld-*` clients (e.g. `"1.9"`), `None` otherwise.
    /// Never put this in a Prometheus label.
    pub version: Option<String>,
}

impl Default for ClientInfo {
    fn default() -> Self {
        Self {
            platform: ClientPlatform::Other,
            version: None,
        }
    }
}

const PREFIX: &str = "HachimiWorld-";

/// Fast, zero-allocation platform classification for hot paths (tracing spans, request counters).
/// @since 261216
pub fn parse_platform(ua: Option<&str>) -> ClientPlatform {
    let Some(ua) = ua.map(str::trim).filter(|s| !s.is_empty()) else {
        return ClientPlatform::Other;
    };

    if let Some(rest) = ua.strip_prefix(PREFIX) {
        let token = rest.split_whitespace().next().unwrap_or("");
        let platform_part = token.split_once('/').map_or(token, |(p, _)| p);
        match platform_part {
            "android" => return ClientPlatform::Android,
            "ios" => return ClientPlatform::Ios,
            "jvm" => return ClientPlatform::Jvm,
            "wasm" => return ClientPlatform::Wasm,
            "js" => return ClientPlatform::Js,
            _ => {}
        }
    }

    if ua.contains("Mozilla/") {
        ClientPlatform::Browser
    } else {
        ClientPlatform::Other
    }
}

/// Parses a `User-Agent` header into a closed [ClientPlatform] and an optional normalized
/// `major.minor` version string.
/// @since 261216
pub fn parse_user_agent(ua: Option<&str>) -> ClientInfo {
    let platform = parse_platform(ua);
    let version = match (platform, ua.map(str::trim).and_then(|s| s.strip_prefix(PREFIX))) {
        (
            ClientPlatform::Android
            | ClientPlatform::Ios
            | ClientPlatform::Jvm
            | ClientPlatform::Wasm
            | ClientPlatform::Js,
            Some(rest),
        ) => rest
            .split_whitespace()
            .next()
            .and_then(|token| token.split_once('/'))
            .and_then(|(_, v)| normalize_major_minor(v)),
        _ => None,
    };
    ClientInfo { platform, version }
}

/// Extracts `<major>.<minor>` from a semver-like string (e.g. `1.9.1-beta.2` -> `"1.9"`).
/// Rejects out-of-range or non-numeric components so spoofed values stay bounded.
fn normalize_major_minor(raw: &str) -> Option<String> {
    // Strip any prerelease / build suffix before parsing numeric components
    let core = raw.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major_str = parts.next()?;
    let minor_str = parts.next()?;
    if major_str.is_empty() || minor_str.is_empty() || major_str.len() > 3 || minor_str.len() > 3 {
        return None;
    }
    if !major_str.bytes().all(|b| b.is_ascii_digit()) || !minor_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let major: u16 = major_str.parse().ok()?;
    let minor: u16 = minor_str.parse().ok()?;
    if major > 999 || minor > 999 {
        return None;
    }
    Some(format!("{major}.{minor}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_hachimi_world_client_platforms() {
        let cases = [
            ("HachimiWorld-android/1.9.1 (Google; Pixel 8; 14)", ClientPlatform::Android, Some("1.9")),
            ("HachimiWorld-ios/1.10.0-beta.1 (iPhone; iOS)", ClientPlatform::Ios, Some("1.10")),
            ("HachimiWorld-jvm/2.0.3 (macOS 15)", ClientPlatform::Jvm, Some("2.0")),
            ("HachimiWorld-wasm/1.9.2 (Mozilla/5.0; MacIntel)", ClientPlatform::Wasm, Some("1.9")),
            ("HachimiWorld-js/1.8 (Mozilla/5.0; Win32)", ClientPlatform::Js, Some("1.8")),
        ];
        for (ua, expected_platform, expected_ver) in cases {
            let parsed = parse_user_agent(Some(ua));
            assert_eq!(parsed.platform, expected_platform, "ua={ua}");
            assert_eq!(parsed.version.as_deref(), expected_ver, "ua={ua}");
        }
    }

    #[test]
    fn classifies_browsers_and_unknown_agents() {
        assert_eq!(
            parse_user_agent(Some("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)")),
            ClientInfo { platform: ClientPlatform::Browser, version: None }
        );
        assert_eq!(
            parse_user_agent(Some("curl/8.7.1")),
            ClientInfo { platform: ClientPlatform::Other, version: None }
        );
        assert_eq!(parse_user_agent(None), ClientInfo::default());
        assert_eq!(parse_user_agent(Some("   ")), ClientInfo::default());
    }

    #[test]
    fn rejects_spoofed_or_malformed_versions() {
        assert_eq!(
            parse_user_agent(Some("HachimiWorld-android/999999.1 (evil)")),
            ClientInfo { platform: ClientPlatform::Android, version: None }
        );
        assert_eq!(
            parse_user_agent(Some("HachimiWorld-android/not-a-version")),
            ClientInfo { platform: ClientPlatform::Android, version: None }
        );
        assert_eq!(
            parse_user_agent(Some("HachimiWorld-unknown/1.2.3")),
            ClientInfo { platform: ClientPlatform::Other, version: None }
        );
    }
}
