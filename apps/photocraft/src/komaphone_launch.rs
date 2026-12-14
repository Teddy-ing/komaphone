//! Process-scoped defaults and `komaphone://` deep-link parsing.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub const MAX_DEEP_LINK_BYTES: usize = 512;
const MAX_ENDPOINT_BYTES: usize = 256;

/// Parsed `komaphone://join/<CODE_OR_TOKEN>[?endpoint=<https_or_loopback_url>]` launch URI.
/// Debug output redacts `code_or_token` so secrets are never written to logs.
#[derive(Clone, PartialEq, Eq)]
pub struct DeepLinkJoin {
    pub code_or_token: String,
    pub endpoint: Option<String>,
}

impl fmt::Debug for DeepLinkJoin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeepLinkJoin").field("code_or_token", &"<redacted>").field("endpoint", &self.endpoint).finish()
    }
}

pub fn is_komaphone_uri(raw: &str) -> bool {
    raw.get(..12).is_some_and(|prefix| prefix.eq_ignore_ascii_case("komaphone://"))
}

fn percent_decode_ascii(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let Some(&hi) = bytes.get(i + 1) else {
                return Err("Incomplete percent-encoding in URI".into());
            };
            let Some(&lo) = bytes.get(i + 2) else {
                return Err("Incomplete percent-encoding in URI".into());
            };
            let hex = [hi, lo];
            let hex_str = std::str::from_utf8(&hex).map_err(|_| "Invalid percent-encoding in URI".to_owned())?;
            let byte = u8::from_str_radix(hex_str, 16).map_err(|_| "Invalid percent-encoding in URI".to_owned())?;
            if !byte.is_ascii_graphic() {
                return Err("Control or non-ASCII bytes are not allowed in endpoint URI".into());
            }
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "Invalid UTF-8 in URI".into())
}

fn validate_endpoint_url(raw: &str) -> Result<String, String> {
    let decoded = percent_decode_ascii(raw)?;
    if decoded.is_empty()
        || decoded.len() > MAX_ENDPOINT_BYTES
        || decoded.chars().any(|c| c.is_control() || c.is_whitespace())
        || decoded.contains("..")
        || decoded.contains('@')
        || decoded.contains('?')
        || decoded.contains('#')
        || decoded.contains('\\')
    {
        return Err("Invalid endpoint URL in komaphone:// link".into());
    }
    let trimmed = decoded.strip_suffix('/').unwrap_or(&decoded);
    let (scheme, authority) = if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https", rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        ("http", rest)
    } else {
        return Err("Endpoint URL must use HTTPS or loopback HTTP".into());
    };
    if authority.is_empty() || authority.contains('/') {
        return Err("Endpoint URL must be an origin without a path".into());
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6_str, tail)) = after_open.split_once(']') else {
            return Err("Invalid IPv6 host in endpoint URL".into());
        };
        let ip: Ipv6Addr = ipv6_str.parse().map_err(|_| "Invalid IPv6 host in endpoint URL".to_owned())?;
        let port = if tail.is_empty() {
            None
        } else if let Some(port_str) = tail.strip_prefix(':') {
            let p: u16 = port_str.parse().map_err(|_| "Invalid port in endpoint URL".to_owned())?;
            if p == 0 {
                return Err("Endpoint port must be nonzero".into());
            }
            Some(p)
        } else {
            return Err("Invalid host/port in endpoint URL".into());
        };
        (format!("[{ip}]"), port)
    } else {
        let (host_str, port) = match authority.split_once(':') {
            Some((h, p_str)) => {
                if p_str.contains(':') {
                    return Err("Invalid host/port in endpoint URL".into());
                }
                let p: u16 = p_str.parse().map_err(|_| "Invalid port in endpoint URL".to_owned())?;
                if p == 0 {
                    return Err("Endpoint port must be nonzero".into());
                }
                (h, Some(p))
            }
            None => (authority, None),
        };
        if host_str.is_empty()
            || host_str.starts_with('.')
            || host_str.ends_with('.')
            || host_str.starts_with('-')
            || host_str.ends_with('-')
            || !host_str.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return Err("Invalid host in endpoint URL".into());
        }
        (host_str.to_ascii_lowercase(), port)
    };

    if scheme == "http" {
        let is_loopback = host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if !is_loopback {
            return Err("HTTP endpoints are only allowed for numeric loopback addresses".into());
        }
    }

    Ok(match port {
        Some(p) => format!("{scheme}://{host}:{p}"),
        None => format!("{scheme}://{host}"),
    })
}

pub fn parse_join_uri(raw: &str) -> Result<DeepLinkJoin, String> {
    if raw.is_empty() || raw.len() > MAX_DEEP_LINK_BYTES {
        return Err("komaphone:// URI is empty or exceeds 512 bytes".into());
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("komaphone:// URI contains control or whitespace characters".into());
    }
    if raw.contains('#') || raw.contains("..") || raw.contains('\\') {
        return Err("komaphone:// URI contains disallowed characters".into());
    }
    if !is_komaphone_uri(raw) {
        return Err("Unsupported URI scheme".into());
    }
    let after_scheme = &raw[12..];
    let (authority_and_path, query) = match after_scheme.split_once('?') {
        Some((head, q)) => (head, Some(q)),
        None => (after_scheme, None),
    };
    if authority_and_path.contains('@') {
        return Err("Credentials are not allowed in komaphone:// URIs".into());
    }
    let Some((host, code_or_token)) = authority_and_path.split_once('/') else {
        return Err("komaphone:// URI must have the form komaphone://join/<CODE_OR_TOKEN>".into());
    };
    if !host.eq_ignore_ascii_case("join") {
        return Err("Unsupported komaphone:// action".into());
    }
    if code_or_token.is_empty() || code_or_token.contains('/') || !code_or_token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("Invalid invite code or token in komaphone:// URI".into());
    }

    let mut endpoint = None;
    if let Some(q) = query {
        if q.is_empty() {
            return Err("Empty query string in komaphone:// URI".into());
        }
        for pair in q.split('&') {
            let Some((key, value)) = pair.split_once('=') else {
                return Err("Malformed query parameter in komaphone:// URI".into());
            };
            if key != "endpoint" {
                return Err("Unsupported query parameter in komaphone:// URI".into());
            }
            if endpoint.is_some() {
                return Err("Duplicate endpoint parameter in komaphone:// URI".into());
            }
            endpoint = Some(validate_endpoint_url(value)?);
        }
    }

    Ok(DeepLinkJoin { code_or_token: code_or_token.to_owned(), endpoint })
}

/// Validates any `komaphone://` deep-link arguments without touching filesystem paths.
/// Returns `(valid_inputs, redacted_errors)` and logs accepted links with redacted tokens.
pub fn sanitize_launch_inputs(inputs: Vec<String>) -> (Vec<String>, Vec<String>) {
    let mut valid = Vec::with_capacity(inputs.len());
    let mut errors = Vec::new();
    for item in inputs {
        if is_komaphone_uri(&item) {
            match parse_join_uri(&item) {
                Ok(parsed) => {
                    log::info!("accepted komaphone deep link: {parsed:?}");
                    valid.push(item);
                }
                Err(err) => {
                    log::warn!("ignored invalid komaphone deep link: {err}");
                    errors.push(err);
                }
            }
        } else {
            valid.push(item);
        }
    }
    (valid, errors)
}

/// This convenience default does not connect, change trust, or authorize a public route.
/// Other supported endpoints remain enterable explicitly in the lobby.
pub fn private_endpoint(value: &str) -> Result<String, String> {
    let origin = value.strip_suffix('/').unwrap_or(value);
    let address = origin.strip_prefix("https://").ok_or("KOMAPHONE_SERVICE_ENDPOINT must be a private HTTPS IPv4 address with a port")?;
    let (host, port) = address.split_once(':').ok_or("KOMAPHONE_SERVICE_ENDPOINT needs an explicit port")?;
    let ip: Ipv4Addr = host.parse().map_err(|_| "KOMAPHONE_SERVICE_ENDPOINT needs a private IPv4 address")?;
    let port: u16 = port.parse().map_err(|_| "KOMAPHONE_SERVICE_ENDPOINT has an invalid port")?;
    if !ip.is_private() || port == 0 {
        return Err("KOMAPHONE_SERVICE_ENDPOINT must use a private address and a nonzero port".into());
    }
    Ok(format!("https://{ip}:{port}"))
}

/// Keep the original process alive through a pre-window GPU fallback. Launchers
/// waiting on it must keep the profile locked while the replacement edits it.
pub fn wait_for_gpu_fallback(mut child: std::process::Child) -> std::io::Result<()> {
    let status = child.wait()?;
    if status.success() { Ok(()) } else { Err(std::io::Error::other(format!("CPU compatibility process exited with {status}"))) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_fallback_child_fixture() {
        if let Ok(code) = std::env::var(crate::komaphone_env::TEST_GPU_FALLBACK_EXIT) {
            std::thread::sleep(std::time::Duration::from_millis(80));
            std::process::exit(code.parse().unwrap());
        }
    }

    #[test]
    fn gpu_fallback_waits_for_child_and_propagates_failure() {
        let _spawns = crate::CHILD_SPAWNS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        for code in [0, 7] {
            let start = std::time::Instant::now();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "komaphone_launch::tests::gpu_fallback_child_fixture", "--nocapture"])
                .env(crate::komaphone_env::TEST_GPU_FALLBACK_EXIT, code.to_string())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            assert_eq!(wait_for_gpu_fallback(child).is_ok(), code == 0);
            assert!(start.elapsed() >= std::time::Duration::from_millis(80));
        }
    }

    #[test]
    fn private_launcher_endpoint_accepts_lan_origins_only() {
        assert_eq!(private_endpoint("https://10.0.0.40:43127/").unwrap(), "https://10.0.0.40:43127");
        for input in [
            "http://10.0.0.40:43127",
            "https://8.8.8.8:443",
            "https://127.0.0.1:43127",
            "https://example.com:443",
            "https://user@10.0.0.40:43127",
            "https://10.0.0.40:43127/path",
            "https://10.0.0.40:43127?x=1",
            "https://10.0.0.40:43127#fragment",
            "https://10.0.0.40:0",
            "https://10.0.0.40:65536",
            "https://10.0.0.40",
        ] {
            assert!(private_endpoint(input).is_err(), "{input}");
        }
    }

    #[test]
    fn deep_link_join_parser_accepts_bounded_uris_and_rejects_traversal_creds_and_insecure_endpoints() {
        let short = parse_join_uri("komaphone://join/ABCD-EFGH").unwrap();
        assert_eq!(short.code_or_token, "ABCD-EFGH");
        assert_eq!(short.endpoint, None);
        assert!(!format!("{short:?}").contains("ABCD-EFGH"), "Debug must redact invite secret/code");

        let with_https = parse_join_uri("komaphone://join/ABCD-EFGH?endpoint=https://Sync.Example.com:8443/").unwrap();
        assert_eq!(with_https.code_or_token, "ABCD-EFGH");
        assert_eq!(with_https.endpoint.as_deref(), Some("https://sync.example.com:8443"));

        let with_encoded = parse_join_uri("komaphone://join/0123:4567:secretTok?endpoint=http%3A%2F%2F127.0.0.1%3A43127").unwrap();
        assert_eq!(with_encoded.code_or_token, "0123:4567:secretTok");
        assert_eq!(with_encoded.endpoint.as_deref(), Some("http://127.0.0.1:43127"));

        let with_v6_loopback = parse_join_uri("komaphone://join/ABCD-EFGH?endpoint=http://[::1]:43127").unwrap();
        assert_eq!(with_v6_loopback.endpoint.as_deref(), Some("http://[::1]:43127"));

        let oversized = format!("komaphone://join/{}", "A".repeat(MAX_DEEP_LINK_BYTES));
        for bad in [
            "",
            "https://join/ABCD-EFGH",
            "komaphone://open/ABCD-EFGH",
            "komaphone://join/",
            "komaphone://join/ABCD-EFGH/extra",
            "komaphone://join/../secret",
            "komaphone://join/ABCD\x00EFGH",
            "komaphone://join/ABCD\nEFGH",
            "komaphone://user:pass@join/ABCD-EFGH",
            "komaphone://join/ABCD-EFGH#frag",
            "komaphone://join/ABCD-EFGH?other=1",
            "komaphone://join/ABCD-EFGH?endpoint=http://example.com",
            "komaphone://join/ABCD-EFGH?endpoint=http://localhost:43127",
            "komaphone://join/ABCD-EFGH?endpoint=https://user:pass@sync.example.com",
            "komaphone://join/ABCD-EFGH?endpoint=https://sync.example.com/path",
            "komaphone://join/ABCD-EFGH?endpoint=https://sync.example.com/..",
            "komaphone://join/ABCD-EFGH?endpoint=https://sync.example.com:0",
            &oversized,
        ] {
            assert!(parse_join_uri(bad).is_err(), "must reject {bad:?}");
        }
    }
}
