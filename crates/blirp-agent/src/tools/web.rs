//! SSRF-safe `web_fetch` tool with IP/DNS validation, HTML stripping, and strict
//! raw/text size caps.

use crate::tools::ToolOutput;
use serde_json::Value as JsonValue;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RAW_BYTES: usize = 256 * 1024; // 256 KiB raw response cap
const MAX_OUTPUT_CHARS: usize = 32 * 1024; // 32 KiB text cap
const MAX_REDIRECTS: usize = 5;

/// Returns `true` if `ip` is loopback, private, link-local, CGNAT, ULA,
/// unspecified, broadcast, multicast, or an IPv4-mapped/compatible/NAT64/6to4
/// IPv6 equivalent.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    let oct = v4.octets();
    let is_cgnat = oct[0] == 100 && (oct[1] & 0b1100_0000) == 64; // 100.64.0.0/10
    let is_current_net = oct[0] == 0; // 0.0.0.0/8
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || is_cgnat
        || is_current_net
}

fn is_blocked_v6(v6: Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_blocked_v4(mapped);
    }
    if let Some(compat) = v6.to_ipv4() {
        return is_blocked_v4(compat);
    }
    let segs = v6.segments();
    // NAT64 well-known prefix 64:ff9b::/96 embeds an IPv4 address in segments 6..8.
    if segs[0] == 0x0064
        && segs[1] == 0xff9b
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        if is_blocked_v4(embedded) {
            return true;
        }
    }
    // 6to4 prefix 2002::/16 embeds an IPv4 address in segments 1..3.
    if segs[0] == 0x2002 {
        let embedded = Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            (segs[1] & 0xff) as u8,
            (segs[2] >> 8) as u8,
            (segs[2] & 0xff) as u8,
        );
        if is_blocked_v4(embedded) {
            return true;
        }
    }
    let seg0 = segs[0];
    let is_ula = (seg0 & 0xfe00) == 0xfc00; // fc00::/7
    let is_link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
    v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || is_ula || is_link_local
}

fn is_blocked_hostname(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower.is_empty() || lower == "localhost" || lower.ends_with(".localhost")
}

/// Validate that `url` uses `http`/`https`, does not target a blocked host or
/// IP, and resolve its DNS addresses so callers can pin them with
/// `reqwest::ClientBuilder::resolve_to_addrs`.
pub async fn resolve_and_validate_url(
    url: &reqwest::Url,
) -> Result<(String, Vec<SocketAddr>), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported URL scheme `{}`; only http:// and https:// are allowed",
            url.scheme()
        ));
    }
    let Some(host) = url.host_str() else {
        return Err("URL must include a host".into());
    };
    if is_blocked_hostname(host) {
        return Err(format!("refusing blocked host `{host}`"));
    }

    let port = url.port_or_known_default().unwrap_or(80);
    // Strip IPv6 brackets if present when parsing a literal IP.
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            return Err(format!("refusing blocked IP address `{ip}`"));
        }
        return Ok((bare_host.to_string(), vec![SocketAddr::new(ip, port)]));
    }

    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((bare_host, port))
        .await
        .map_err(|e| format!("DNS resolution failed for `{bare_host}`: {e}"))?
        .collect();

    if resolved.is_empty() {
        return Err(format!(
            "DNS resolution returned no addresses for `{bare_host}`"
        ));
    }
    for addr in &resolved {
        if is_blocked_ip(addr.ip()) {
            return Err(format!(
                "refusing host `{bare_host}` resolving to blocked IP `{}`",
                addr.ip()
            ));
        }
    }
    Ok((bare_host.to_string(), resolved))
}

/// Strip `<script>`/`<style>` blocks, HTML comments, and tags from an HTML
/// document, returning compact readable plain text.
pub fn strip_html(html: &str) -> String {
    let mut cleaned = strip_block_elements(html);
    cleaned = strip_comments(&cleaned);

    let mut out = String::with_capacity(cleaned.len().min(MAX_OUTPUT_CHARS));
    let mut chars = cleaned.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut tag = String::new();
            for tc in chars.by_ref() {
                if tc == '>' {
                    break;
                }
                if tag.len() < 32 {
                    tag.push(tc);
                }
            }
            let tag_name = tag
                .trim()
                .trim_start_matches('/')
                .split(|ch: char| ch.is_whitespace() || ch == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                tag_name.as_str(),
                "p" | "div"
                    | "br"
                    | "li"
                    | "tr"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "section"
                    | "article"
                    | "header"
                    | "footer"
                    | "pre"
                    | "blockquote"
            ) {
                out.push('\n');
            }
        } else {
            out.push(c);
        }
    }

    let decoded = decode_basic_entities(&out);
    collapse_blank_lines(&decoded)
}

fn strip_block_elements(input: &str) -> String {
    let mut current = input.to_string();
    for tag in ["script", "style", "noscript"] {
        current = strip_tag_block(&current, tag);
    }
    current
}

fn strip_tag_block(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}");
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while pos < input.len() {
        let Some(rel_start) = lower[pos..].find(&open_pat) else {
            out.push_str(&input[pos..]);
            break;
        };
        let start = pos + rel_start;
        // Ensure tag boundary (next char is whitespace, '>', or '/').
        let after_name = start + open_pat.len();
        let boundary_ok = lower
            .as_bytes()
            .get(after_name)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/');
        if !boundary_ok {
            out.push_str(&input[pos..after_name]);
            pos = after_name;
            continue;
        }
        out.push_str(&input[pos..start]);
        if let Some(rel_close) = lower[after_name..].find(&close_pat) {
            let close_start = after_name + rel_close;
            if let Some(rel_gt) = lower[close_start..].find('>') {
                pos = close_start + rel_gt + 1;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    out
}

fn strip_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while pos < input.len() {
        let Some(rel_start) = input[pos..].find("<!--") else {
            out.push_str(&input[pos..]);
            break;
        };
        let start = pos + rel_start;
        out.push_str(&input[pos..start]);
        if let Some(rel_end) = input[start + 4..].find("-->") {
            pos = start + 4 + rel_end + 3;
        } else {
            break;
        }
    }
    out
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::new();
    let mut blank_run = 0usize;
    for raw_line in s.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            blank_run += 1;
            if blank_run == 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        }
    }
    out.trim().to_string()
}

/// Fetch an HTTP/HTTPS URL safely with SSRF checks, redirect validation, HTML
/// stripping, and strict size caps.
pub async fn web_fetch(
    _http: &reqwest::Client,
    args: &JsonValue,
    cancel: CancellationToken,
) -> ToolOutput {
    let Some(raw_url) = args
        .get("url")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolOutput::err("missing required string argument `url`");
    };

    let max_chars = args
        .get("max_chars")
        .and_then(JsonValue::as_u64)
        .map(|v| (v as usize).clamp(256, MAX_OUTPUT_CHARS))
        .unwrap_or(MAX_OUTPUT_CHARS);

    let mut current_url = match reqwest::Url::parse(raw_url) {
        Ok(u) => u,
        Err(e) => return ToolOutput::err(format!("invalid URL `{raw_url}`: {e}")),
    };

    let fetch_fut = async {
        let mut hops = 0usize;
        let response = loop {
            let (host, addrs) = resolve_and_validate_url(&current_url).await?;
            // Build a dedicated client per hop pinning the validated SocketAddrs
            // with redirects and proxy resolution disabled to prevent DNS rebinding
            // and proxy-assisted SSRF bypasses.
            let hop_client = reqwest::Client::builder()
                .user_agent(concat!("blirp/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(10))
                .timeout(FETCH_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .resolve_to_addrs(&host, &addrs)
                .build()
                .map_err(|e| format!("failed to build HTTP client: {e}"))?;

            let resp = hop_client
                .get(current_url.clone())
                .send()
                .await
                .map_err(|e| format!("request failed: {e}"))?;

            if resp.status().is_redirection() {
                if hops >= MAX_REDIRECTS {
                    return Err(format!("too many redirects (max {MAX_REDIRECTS})"));
                }
                let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    break resp;
                };
                current_url = current_url
                    .join(loc)
                    .map_err(|e| format!("invalid redirect URL `{loc}`: {e}"))?;
                hops += 1;
                continue;
            }
            break resp;
        };

        let status = response.status();
        let final_url = response.url().to_string();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let mut resp = response;
        let mut raw = Vec::new();
        let mut raw_truncated = false;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("failed reading response body: {e}"))?
        {
            let room = MAX_RAW_BYTES.saturating_sub(raw.len());
            if room == 0 {
                raw_truncated = true;
                break;
            }
            if chunk.len() > room {
                raw.extend_from_slice(&chunk[..room]);
                raw_truncated = true;
                break;
            }
            raw.extend_from_slice(&chunk);
        }

        let body_str = String::from_utf8_lossy(&raw).into_owned();
        let processed = if content_type.contains("html")
            || (content_type.is_empty() && body_str.trim_start().starts_with('<'))
        {
            strip_html(&body_str)
        } else {
            collapse_blank_lines(&body_str)
        };

        let mut clipped: String = processed.chars().take(max_chars).collect();
        if processed.chars().count() > max_chars || raw_truncated {
            clipped.push_str("\n\n... [content truncated]");
        }

        if !status.is_success() {
            return Err(format!(
                "HTTP {} fetching {final_url}:\n{clipped}",
                status.as_u16()
            ));
        }

        Ok((final_url, status.as_u16(), clipped))
    };

    let outcome = tokio::select! {
        _ = cancel.cancelled() => Err("web_fetch cancelled".to_string()),
        res = tokio::time::timeout(FETCH_TIMEOUT, fetch_fut) => {
            match res {
                Ok(inner) => inner,
                Err(_) => Err(format!("web_fetch timed out after {}s", FETCH_TIMEOUT.as_secs())),
            }
        }
    };

    match outcome {
        Ok((final_url, status, text)) => {
            let content = if text.is_empty() {
                format!("Fetched {final_url} (HTTP {status}, empty body).")
            } else {
                format!("URL: {final_url}\nStatus: {status}\n\n{text}")
            };
            ToolOutput::ok(content, format!("web_fetch {final_url} ({status})"))
        }
        Err(msg) => ToolOutput::err(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_ssrf_private_loopback_link_local_cgnat_and_ula_ips() {
        for blocked in [
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "::10.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b::169.254.169.254",
            "2002:7f00:0001::",
            "2002:0a00:0001::",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_blocked_ip(ip), "expected {blocked} to be blocked");
        }

        for allowed in ["93.184.216.34", "1.1.1.1", "8.8.8.8", "2606:2800:220:1::"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_blocked_ip(ip), "expected {allowed} to be allowed");
        }
    }

    #[test]
    fn strip_html_removes_scripts_styles_and_tags() {
        let html = r#"
            <!doctype html>
            <html>
            <head>
                <title>Test Page</title>
                <style>body { color: red; }</style>
                <script>alert("secret");</script>
            </head>
            <body>
                <!-- hidden comment -->
                <h1>Hello &amp; Welcome</h1>
                <p>First <b>paragraph</b> &lt;ok&gt;.</p>
                <p>Second paragraph.</p>
            </body>
            </html>
        "#;
        let text = strip_html(html);
        assert!(text.contains("Hello & Welcome"), "text={text:?}");
        assert!(text.contains("First paragraph <ok>."), "text={text:?}");
        assert!(text.contains("Second paragraph."), "text={text:?}");
        assert!(!text.contains("alert"), "script not stripped: {text:?}");
        assert!(!text.contains("color: red"), "style not stripped: {text:?}");
        assert!(
            !text.contains("hidden comment"),
            "comment not stripped: {text:?}"
        );
    }
}
