//! Opt-in, bounded HTTP probes for explicitly registered local endpoints.
//!
//! This module performs no discovery and emits no metrics or logs. The only
//! result is a coarse health observation. A matching ID is a protocol check,
//! not authentication: another local process can impersonate an instance.
//! Callers must not treat it as independently verified identity evidence.

use std::net::IpAddr;
use std::time::Duration;

use serde::Deserialize;

const MAX_URL_LEN: usize = 1024;
const MAX_PATH_LEN: usize = 512;
const MAX_BODY_LEN: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(2);

/// A point observation, deliberately containing no endpoint or response data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeResult {
    Healthy,
    Unknown,
}

/// Check one user-specified endpoint against its registered instance ID.
///
/// Accepted URLs have the form `http://127.0.0.1:PORT/path` or
/// `http://[::1]:PORT/path`. Any numeric loopback IPv4 address is allowed;
/// IPv6 must be `::1`. The port must be explicit and nonzero. The path is
/// required, at most 512 bytes, and contains only ASCII unreserved characters
/// and `/`; queries, fragments, percent-encoding, and dot segments are not
/// accepted. IDs are exactly 32 lowercase hexadecimal ASCII characters.
///
/// Failures, including invalid input, timeouts, non-2xx status codes, oversized
/// or invalid JSON, and mismatched IDs, all produce `Unknown` without details.
/// Redirects and proxies are disabled. This function neither logs nor retains
/// the URL, ID, or response in its result.
pub async fn probe(endpoint: &str, registered_instance_id: &str) -> ProbeResult {
    if !valid_id(registered_instance_id) || !valid_endpoint(endpoint) {
        return ProbeResult::Unknown;
    }
    match probe_inner(endpoint, registered_instance_id).await {
        Some(()) => ProbeResult::Healthy,
        None => ProbeResult::Unknown,
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// Parse the authority before handing the URL to reqwest. In particular, URL
// parsers may normalize abbreviated, octal, or integer IPv4 addresses, and
// may erase an explicit default port; none of these forms is accepted here.
pub(crate) fn endpoint_allowed(endpoint: &str) -> bool {
    valid_endpoint(endpoint)
}

fn valid_endpoint(endpoint: &str) -> bool {
    if endpoint.len() > MAX_URL_LEN {
        return false;
    }
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return false;
    };
    let Some((authority, path_tail)) = rest.split_once('/') else {
        return false;
    };
    let path_len = path_tail.len() + 1;
    if path_len > MAX_PATH_LEN
        || !path_tail
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/'))
        || path_tail
            .split('/')
            .any(|segment| segment == "." || segment == "..")
    {
        return false;
    }
    let (host, port) = if let Some(ipv6) = authority.strip_prefix('[') {
        let Some((host, rest)) = ipv6.split_once(']') else {
            return false;
        };
        let Some(port) = rest.strip_prefix(':') else {
            return false;
        };
        // Brackets must contain an IPv6 literal, never IPv4 or a host name.
        if !matches!(host.parse::<IpAddr>(), Ok(IpAddr::V6(ip)) if ip.is_loopback()) {
            return false;
        }
        (host, port)
    } else {
        let Some((host, port)) = authority.split_once(':') else {
            return false;
        };
        if !matches!(host.parse::<IpAddr>(), Ok(IpAddr::V4(ip)) if ip.is_loopback()) {
            return false;
        }
        (host, port)
    };
    !host.is_empty()
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && matches!(port.parse::<u16>(), Ok(1..=u16::MAX))
}

#[derive(Deserialize)]
struct HealthResponse {
    // serde rejects missing, non-string, and duplicate instance_id fields.
    instance_id: String,
}

async fn probe_inner(endpoint: &str, registered_instance_id: &str) -> Option<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TOTAL_TIMEOUT)
        .build()
        .ok()?;
    let mut response = client.get(endpoint).send().await.ok()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|n| n > MAX_BODY_LEN as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_BODY_LEN - body.len() {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    let parsed: HealthResponse = serde_json::from_slice(&body).ok()?;
    if valid_id(&parsed.instance_id) && parsed.instance_id == registered_instance_id {
        Some(())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_ID: &str = "1123456789abcdef0123456789abcdef";

    fn response(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    async fn fake_server(reply: Vec<u8>) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0; 2048];
            let _ = stream.read(&mut buf).await;
            // The client may reject a response before consuming its body.
            let _ = stream.write_all(&reply).await;
        });
        (format!("http://{address}/health"), task)
    }

    async fn check(reply: Vec<u8>, expected: ProbeResult) {
        let (url, task) = fake_server(reply).await;
        assert_eq!(probe(&url, ID).await, expected);
        task.await.unwrap();
    }

    #[test]
    fn input_validation_is_strict() {
        for good in [
            "http://127.0.0.1:80/",
            "http://127.1.2.3:65535/a-b_c.~d/",
            "http://[::1]:8080/health",
        ] {
            assert!(valid_endpoint(good), "{good}");
        }
        for bad in [
            "http://localhost:80/",
            "http://127.1:80/",
            "http://2130706433:80/",
            "http://0177.0.0.1:80/",
            "http://127.0.0.1/",
            "http://127.0.0.1:0/",
            "http://127.0.0.1:65536/",
            "http://127.0.0.1:+80/",
            "http://127.0.0.1:80",
            "https://127.0.0.1:80/",
            "http://user@127.0.0.1:80/",
            "http://@127.0.0.1:80/",
            "http://192.168.1.1:80/",
            "http://[::ffff:127.0.0.1]:80/",
            "http://[::2]:80/",
            "http://[::1%25lo]:80/",
            "http://127.0.0.1:80/a?b",
            "http://127.0.0.1:80/#x",
            "http://127.0.0.1:80/%2f",
            "http://127.0.0.1:80/a/../b",
            "http://127.0.0.1:80/a/./b",
            "http://127.0.0.1:80/\\evil",
            "http://127.0.0.1:80/\n",
        ] {
            assert!(!valid_endpoint(bad), "{bad}");
        }
        assert!(!valid_endpoint(&format!(
            "http://127.0.0.1:80/{}",
            "a".repeat(MAX_PATH_LEN)
        )));
        assert!(valid_id(ID));
        for bad in [
            "",
            "0123456789ABCDEF0123456789abcdef",
            "0123456789abcdef0123456789abcdeg",
            "0123456789abcdef",
        ] {
            assert!(!valid_id(bad));
        }
    }

    #[tokio::test]
    async fn matching_json_and_success_status_are_required() {
        let body = format!(r#"{{"instance_id":"{ID}","extra":true}}"#);
        check(response("200 OK", &body), ProbeResult::Healthy).await;
        check(response("204 No Content", ""), ProbeResult::Unknown).await;
        check(response("201 Created", &body), ProbeResult::Healthy).await;
        check(
            response("503 Service Unavailable", &body),
            ProbeResult::Unknown,
        )
        .await;
        check(
            response("200 OK", &format!(r#"{{"instance_id":"{OTHER_ID}"}}"#)),
            ProbeResult::Unknown,
        )
        .await;
        for body in [
            "{}",
            "not json",
            r#"{"instance_id":123}"#,
            r#"{"instance_id":"0123456789ABCDEF0123456789abcdef"}"#,
        ] {
            check(response("200 OK", body), ProbeResult::Unknown).await;
        }
        let duplicate = format!(r#"{{"instance_id":"{ID}","instance_id":"{ID}"}}"#);
        check(response("200 OK", &duplicate), ProbeResult::Unknown).await;
        let trailing = format!(r#"{{"instance_id":"{ID}"}} trailing"#);
        check(response("200 OK", &trailing), ProbeResult::Unknown).await;
    }

    #[tokio::test]
    async fn rejects_oversized_bodies_with_or_without_content_length() {
        let oversized = "x".repeat(MAX_BODY_LEN + 1);
        check(response("200 OK", &oversized), ProbeResult::Unknown).await;
        let chunked = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n", oversized.len(), oversized);
        check(chunked.into_bytes(), ProbeResult::Unknown).await;
    }

    #[tokio::test]
    async fn never_follows_redirects() {
        let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = destination.local_addr().unwrap();
        let reply = format!("HTTP/1.1 302 Found\r\nLocation: http://{address}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        check(reply.into_bytes(), ProbeResult::Unknown).await;
        assert!(timeout(Duration::from_millis(100), destination.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn invalid_input_does_not_connect_and_stalls_time_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/health", listener.local_addr().unwrap());
        assert_eq!(probe(&url, "bad-id").await, ProbeResult::Unknown);
        assert!(timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err());
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(TOTAL_TIMEOUT + Duration::from_millis(200)).await;
            drop(stream);
        });
        assert_eq!(probe(&url, ID).await, ProbeResult::Unknown);
        task.abort();
    }

    #[tokio::test]
    async fn accepts_exact_limit_and_rejects_truncated_or_empty_replies() {
        let prefix = format!(r#"{{"instance_id":"{ID}","padding":""#);
        let suffix = r#""}"#;
        let body = format!(
            "{prefix}{}{suffix}",
            "x".repeat(MAX_BODY_LEN - prefix.len() - suffix.len())
        );
        assert_eq!(body.len(), MAX_BODY_LEN);
        check(response("200 OK", &body), ProbeResult::Healthy).await;
        check(Vec::new(), ProbeResult::Unknown).await;
        let truncated = format!("HTTP/1.1 200 OK\r\nContent-Length: 999\r\nConnection: close\r\n\r\n{{\"instance_id\":\"{ID}\"}}");
        check(truncated.into_bytes(), ProbeResult::Unknown).await;
    }

    #[tokio::test]
    async fn probes_ipv6_loopback_when_available() {
        // Some hosts disable IPv6 entirely; never substitute a remote address.
        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            let _ = stream.read(&mut request).await;
            let body = format!(r#"{{"instance_id":"{ID}"}}"#);
            stream.write_all(&response("200 OK", &body)).await.unwrap();
        });
        assert_eq!(
            probe(&format!("http://{address}/health"), ID).await,
            ProbeResult::Healthy
        );
        task.await.unwrap();
    }
}
