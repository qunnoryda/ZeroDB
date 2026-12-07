//! License rules shared by the providers. Pure functions, no I/O.

use crate::model::License;

/// Splits an `http(s)://` URL into a lowercase host (without `www.`) and the path.
fn split_url(url: &str) -> Option<(String, &str)> {
    let t = url.trim();
    let rest = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    Some((host, path))
}

/// True for Creative Commons license pages and Public Domain dedications on creativecommons.org.
/// Anything else (including missing URLs) is not recognised as open.
pub fn is_open_license_url(url: &str) -> bool {
    match split_url(url) {
        Some((host, path)) if host == "creativecommons.org" => {
            let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
            first == "licenses" || first == "publicdomain"
        }
        _ => false,
    }
}

/// Display name for a Creative Commons or Public Domain URL, e.g. `CC BY-NC-SA 3.0`.
pub fn name_from_url(url: &str) -> Option<String> {
    let (host, path) = split_url(url)?;
    if host != "creativecommons.org" {
        return None;
    }
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match parts.as_slice() {
        ["licenses", code, version, ..] => {
            Some(format!("CC {} {}", code.to_ascii_uppercase(), version))
        }
        ["publicdomain", "zero", version, ..] => Some(format!("CC0 {version}")),
        ["publicdomain", "mark", version, ..] => Some(format!("Public Domain Mark {version}")),
        _ => None,
    }
}

/// License record for a URL. The name is derived when the URL is recognised.
pub fn license_from_url(url: &str) -> License {
    License {
        url: Some(url.trim().to_string()),
        name: name_from_url(url),
        attribution: None,
    }
}

/// Attribution line, e.g. `Artist, CC BY 3.0`. `None` when there is neither artist nor license.
pub fn attribution(artist: &str, license_name: Option<&str>) -> Option<String> {
    match (artist.trim(), license_name) {
        ("", None) => None,
        ("", Some(n)) => Some(n.to_string()),
        (a, None) => Some(a.to_string()),
        (a, Some(n)) => Some(format!("{a}, {n}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_license_urls() {
        let cases = [
            ("https://creativecommons.org/licenses/by/4.0/", true),
            ("http://creativecommons.org/licenses/by-nc-sa/3.0/", true),
            ("https://www.creativecommons.org/licenses/by/2.5/", true),
            ("https://creativecommons.org/publicdomain/zero/1.0/", true),
            ("http://creativecommons.org/publicdomain/mark/1.0/", true),
            ("https://creativecommons.org/", false),
            ("https://example.com/licenses/by/4.0/", false),
            ("https://archive.org/details/x", false),
            ("", false),
            ("not a url", false),
        ];
        for (url, expected) in cases {
            assert_eq!(is_open_license_url(url), expected, "url {url:?}");
        }
    }

    #[test]
    fn license_names() {
        let cases = [
            ("https://creativecommons.org/licenses/by-nc-sa/3.0/", Some("CC BY-NC-SA 3.0")),
            ("https://creativecommons.org/licenses/by/4.0/", Some("CC BY 4.0")),
            ("https://creativecommons.org/publicdomain/zero/1.0/", Some("CC0 1.0")),
            ("https://creativecommons.org/publicdomain/mark/1.0/", Some("Public Domain Mark 1.0")),
            ("https://creativecommons.org/about/", None),
            ("https://example.com/licenses/by/4.0/", None),
        ];
        for (url, expected) in cases {
            assert_eq!(name_from_url(url).as_deref(), expected, "url {url:?}");
        }
    }

    #[test]
    fn attribution_lines() {
        assert_eq!(attribution("Ann", Some("CC BY 3.0")).as_deref(), Some("Ann, CC BY 3.0"));
        assert_eq!(attribution("Ann", None).as_deref(), Some("Ann"));
        assert_eq!(attribution("  ", Some("CC0 1.0")).as_deref(), Some("CC0 1.0"));
        assert_eq!(attribution("", None), None);
    }
}
