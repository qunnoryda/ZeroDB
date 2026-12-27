//! Common model shared by every remote source. Pure data, no I/O.

use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Which remote source a track came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    Subsonic,
    Jamendo,
    InternetArchive,
    Audius,
    /// Внешний адаптер пользователя (`docs/adapters.md`).
    External,
}

impl ProviderKind {
    /// Human-readable name for UI and logs.
    pub fn label(self) -> &'static str {
        match self {
            ProviderKind::Subsonic => "Subsonic / Navidrome",
            ProviderKind::Jamendo => "Jamendo",
            ProviderKind::InternetArchive => "Internet Archive",
            ProviderKind::Audius => "Audius",
            ProviderKind::External => "Адаптер",
        }
    }
}

/// License information as reported by the provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct License {
    /// Canonical license URL, e.g. `https://creativecommons.org/licenses/by/4.0/`.
    pub url: Option<String>,
    /// Short display name, e.g. `CC BY-NC-SA 3.0`.
    pub name: Option<String>,
    /// Text to show next to the track, e.g. `Artist, CC BY 3.0`. Only set for open licenses.
    pub attribution: Option<String>,
}

/// What the user may do with a remote track. Computed by each provider from the license rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Actions {
    pub stream: bool,
    pub download: bool,
    pub open_source_page: bool,
}

/// One track as offered by a remote source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTrack {
    pub provider: ProviderKind,
    /// Provider-specific id. Used to re-query the provider when resolving URLs.
    pub remote_id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
    pub cover_url: Option<String>,
    /// Codec or file extension, e.g. `mp3`, `flac`, `ogg`.
    pub format: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub license: License,
    pub actions: Actions,
    /// Human-facing page on the provider's site.
    pub page_url: Option<String>,
}

/// Everything needed to fetch a stream or a download with an HTTP GET.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadSpec {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// File extension without the dot, used for the cached file.
    pub ext: String,
    pub expected_size: Option<u64>,
    /// Whether the server is known to honour HTTP Range requests (resume).
    pub supports_range: bool,
    /// How the bytes are laid out on the server.
    pub layout: core_model::stream::StreamLayout,
}

/// Converts a JSON string or number to a string. Other JSON types give `None`.
pub(crate) fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Non-empty trimmed string or `None`.
pub(crate) fn nonempty(s: Option<String>) -> Option<String> {
    s.filter(|v| !v.trim().is_empty())
}

/// Decodes the HTML entities some APIs (Jamendo) leave in plain-text fields:
/// `&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, `&#39;`, `&#NNN;`, `&#xHH;`. Anything else is kept as is.
pub(crate) fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let decoded = tail.find(';').filter(|&end| end <= 10).and_then(|end| {
            let ch = match &tail[1..end] {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                n if n.starts_with("#x") || n.starts_with("#X") => {
                    u32::from_str_radix(&n[2..], 16).ok().and_then(char::from_u32)
                }
                n if n.starts_with('#') => n[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            ch.map(|c| (c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod entity_tests {
    use super::decode_entities;

    #[test]
    fn decodes_common_entities_and_keeps_the_rest() {
        assert_eq!(decode_entities("Sirius Music&amp;ArtVision"), "Sirius Music&ArtVision");
        assert_eq!(decode_entities("Rock &#39;n&#x27; Roll &quot;Live&quot;"), "Rock 'n' Roll \"Live\"");
        assert_eq!(decode_entities("A & B &unknown; C&"), "A & B &unknown; C&");
        assert_eq!(decode_entities("plain"), "plain");
    }
}

/// Deserializes a required id that some servers send as a number and others as a string.
pub(crate) fn de_flex_string<'de, D>(d: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Value::deserialize(d)?;
    Ok(value_to_string(&v).unwrap_or_default())
}

/// Deserializes an optional string or number; empty values become `None`.
pub(crate) fn de_opt_flex<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Value::deserialize(d)?;
    Ok(nonempty(value_to_string(&v)))
}

/// Deserializes a field that is either a string or an array of strings, joined with `, `.
pub(crate) fn de_opt_list<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    match Value::deserialize(d)? {
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(value_to_string)
                .filter(|s| !s.trim().is_empty())
                .collect();
            Ok(if parts.is_empty() { None } else { Some(parts.join(", ")) })
        }
        other => Ok(nonempty(value_to_string(&other))),
    }
}

/// Seconds (possibly fractional) to milliseconds. Rejects negative and non-finite values.
pub(crate) fn secs_to_ms(secs: f64) -> Option<u64> {
    if secs.is_finite() && secs >= 0.0 {
        Some((secs * 1000.0).round() as u64)
    } else {
        None
    }
}
