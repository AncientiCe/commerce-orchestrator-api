//! Hardened outbound fetches of documents named by callers: Web Bot Auth key
//! directories and UCP platform profiles.
//!
//! A URL that arrives in a request is attacker-controlled, so a fetch:
//! - goes over HTTPS only, to a URL without credentials or a fragment;
//! - resolves the host once, refuses private, loopback, link-local and other
//!   special-purpose addresses, and pins the connection to the checked
//!   addresses (no DNS rebinding between check and connect);
//! - follows no redirects and uses no proxy;
//! - times out (3 s for DNS and connect, 5 s overall);
//! - reads at most a caller-given number of bytes;
//! - reports how long the document may be cached, from `Cache-Control`.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

/// Why a fetch failed. [`FetchError::kind`] is a fixed label for metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// Not an absolute `https` URL with a host, or it carries credentials or a fragment.
    InvalidUrl,
    /// The host resolved to an address that is not publicly routable.
    ProhibitedAddress,
    /// DNS, connect, TLS or read failure, or a timeout.
    Unreachable,
    /// Any status other than `200`, redirects included.
    Status(u16),
    /// The response declared or delivered more than the size cap.
    TooLarge,
    /// The response's media type is not one the caller accepts.
    MediaType,
}

impl FetchError {
    pub fn kind(&self) -> &'static str {
        match self {
            FetchError::InvalidUrl => "invalid_url",
            FetchError::ProhibitedAddress => "prohibited_address",
            FetchError::Unreachable => "unreachable",
            FetchError::Status(_) => "http_status",
            FetchError::TooLarge => "too_large",
            FetchError::MediaType => "media_type",
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::InvalidUrl => {
                f.write_str("URL must be https without credentials or fragment")
            }
            FetchError::ProhibitedAddress => f.write_str("host resolved to a prohibited address"),
            FetchError::Unreachable => f.write_str("fetch failed"),
            FetchError::Status(status) => write!(f, "server returned HTTP {status}"),
            FetchError::TooLarge => f.write_str("document too large"),
            FetchError::MediaType => f.write_str("unexpected media type"),
        }
    }
}

/// What a caller allows for one fetch.
#[derive(Debug, Clone, Copy)]
pub struct FetchLimits {
    /// Largest body accepted, in bytes.
    pub max_bytes: usize,
    /// Cache lifetime when the response gives no `max-age`.
    pub default_max_age: u64,
    /// Upper bound on any cache lifetime, whatever the response says.
    pub max_max_age: u64,
}

/// A fetched document.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub body: Vec<u8>,
    /// Media type without parameters, lower-cased, when the response named one.
    pub media_type: Option<String>,
    /// Seconds the document may be reused; `0` means do not cache.
    pub max_age_seconds: u64,
}

/// Parse a URL a caller supplied: absolute `https`, a host, no user info, no
/// fragment. Queries are the caller's business.
pub fn https_url(value: &str) -> Result<url::Url, FetchError> {
    let url = url::Url::parse(value).map_err(|_| FetchError::InvalidUrl)?;
    if url.scheme() != "https"
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(FetchError::InvalidUrl);
    }
    Ok(url)
}

/// True only for publicly routable unicast addresses.
pub fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_unspecified()
                || ip.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(ip) => {
            // Accept only global unicast; reject transition/mapped and special ranges.
            let segments = ip.segments();
            segments[0] & 0xe000 == 0x2000
                && !(segments[0] == 0x2001 && segments[1] <= 0x1ff)
                && !(segments[0] == 0x2001 && segments[1] == 0xdb8)
                && segments[0] != 0x2002
        }
    }
}

/// Seconds a response may be cached under `cache_control`: `0` for
/// `no-store`/`no-cache`, else `max-age` (or `default`), capped at `cap`.
pub fn cache_lifetime(cache_control: &str, default: u64, cap: u64) -> u64 {
    let directives = || cache_control.split(',').map(str::trim);
    if directives().any(|d| {
        let name = d.split('=').next().unwrap_or("").trim();
        name.eq_ignore_ascii_case("no-store") || name.eq_ignore_ascii_case("no-cache")
    }) {
        return 0;
    }
    directives()
        .find_map(|d| {
            let (name, value) = d.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("max-age")
                .then(|| value.trim().trim_matches('"').parse::<u64>().ok())?
        })
        .unwrap_or(default)
        .min(cap)
}

/// GET `url` under the rules in the module documentation. `accept` is sent as
/// the `Accept` header; `media_types`, when not empty, lists the media types
/// the response must declare.
pub async fn fetch(
    url: &url::Url,
    accept: &str,
    media_types: &[&str],
    limits: FetchLimits,
) -> Result<Fetched, FetchError> {
    let url = https_url(url.as_str())?;
    let host = url.host_str().ok_or(FetchError::InvalidUrl)?.to_string();
    let port = url.port_or_known_default().ok_or(FetchError::InvalidUrl)?;
    // An IP literal host comes back from `lookup_host` unchanged, so it is
    // checked the same way as a name.
    let lookup_host = host.trim_start_matches('[').trim_end_matches(']');
    let addresses: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::lookup_host((lookup_host, port)),
    )
    .await
    .map_err(|_| FetchError::Unreachable)?
    .map_err(|_| FetchError::Unreachable)?
    .collect();
    if addresses.is_empty() || addresses.iter().any(|a| !public_address(a.ip())) {
        return Err(FetchError::ProhibitedAddress);
    }
    let client = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(5))
        .resolve_to_addrs(&host, &addresses)
        .build()
        .map_err(|_| FetchError::Unreachable)?;
    let mut response = client
        .get(url)
        .header("accept", accept)
        .send()
        .await
        .map_err(|_| FetchError::Unreachable)?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(FetchError::Status(response.status().as_u16()));
    }
    let media_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
    if !media_types.is_empty()
        && !media_type
            .as_deref()
            .is_some_and(|m| media_types.iter().any(|t| t.eq_ignore_ascii_case(m)))
    {
        return Err(FetchError::MediaType);
    }
    let max_age_seconds = cache_lifetime(
        response
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        limits.default_max_age,
        limits.max_max_age,
    );
    if response
        .content_length()
        .is_some_and(|size| size > limits.max_bytes as u64)
    {
        return Err(FetchError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| FetchError::Unreachable)?
    {
        if body.len() + chunk.len() > limits.max_bytes {
            return Err(FetchError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Fetched {
        body,
        media_type,
        max_age_seconds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: FetchLimits = FetchLimits {
        max_bytes: 1024,
        default_max_age: 60,
        max_max_age: 300,
    };

    #[test]
    fn only_https_urls_without_credentials_or_fragments_are_accepted() {
        assert!(https_url("https://platform.example/profile.json").is_ok());
        assert!(https_url("https://platform.example/profile.json?v=1").is_ok());
        for bad in [
            "http://platform.example/profile.json",
            "ftp://platform.example/profile.json",
            "https://user:pw@platform.example/profile.json",
            "https://platform.example/profile.json#frag",
            "file:///etc/passwd",
            "not a url",
            "/relative/profile.json",
        ] {
            assert_eq!(https_url(bad).unwrap_err(), FetchError::InvalidUrl, "{bad}");
        }
    }

    #[test]
    fn private_and_special_addresses_are_not_public() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "192.0.0.8",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "2001:db8::1",
            "2002::1",
            "ff02::1",
        ] {
            assert!(!public_address(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["93.184.216.34", "8.8.8.8", "2606:4700::1111"] {
            assert!(public_address(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn cache_lifetime_honours_max_age_within_the_cap() {
        assert_eq!(cache_lifetime("public, max-age=120", 60, 300), 120);
        assert_eq!(cache_lifetime("max-age=\"30\"", 60, 300), 30);
        assert_eq!(cache_lifetime("MAX-AGE=90", 60, 300), 90);
        assert_eq!(cache_lifetime("max-age=86400", 60, 300), 300);
        assert_eq!(cache_lifetime("", 60, 300), 60);
        assert_eq!(cache_lifetime("public", 60, 300), 60);
        assert_eq!(cache_lifetime("max-age=600, no-store", 60, 300), 0);
        assert_eq!(cache_lifetime("no-cache", 60, 300), 0);
        assert_eq!(cache_lifetime("max-age=abc", 60, 300), 60);
    }

    #[tokio::test]
    async fn loopback_and_private_hosts_are_refused_before_connecting() {
        for url in [
            "https://127.0.0.1/profile.json",
            "https://[::1]/profile.json",
            "https://10.0.0.1/profile.json",
            "https://169.254.169.254/latest/meta-data",
            "https://localhost/profile.json",
        ] {
            let url = url::Url::parse(url).unwrap();
            assert_eq!(
                fetch(&url, "application/json", &[], LIMITS)
                    .await
                    .unwrap_err(),
                FetchError::ProhibitedAddress,
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn plain_http_is_refused() {
        let url = url::Url::parse("http://platform.example/profile.json").unwrap();
        assert_eq!(
            fetch(&url, "application/json", &[], LIMITS)
                .await
                .unwrap_err(),
            FetchError::InvalidUrl
        );
    }
}
