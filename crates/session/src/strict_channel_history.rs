//! Native-only, single-page reader for an explicit channel-history request.
//! A stored continuation is untrusted until it matches the selected collection.
use std::time::Duration;

use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    HeaderMap,
};
use serde_json::Value;

use crate::scope::GRAPH;

const MAX_ROOTS: usize = 50;
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const HISTORY_TIMEOUT: Duration = Duration::from_secs(30);

/// Deliberately excludes response bodies, URLs, credentials and transport errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ChannelHistoryError {
    #[error("channel history request stopped")]
    Stopped,
    #[error("invalid channel history continuation")]
    InvalidCursor,
    #[error("channel history is unavailable")]
    Unavailable,
    #[error("unauthorized channel history request")]
    Unauthorized,
    #[error("channel history access denied")]
    Denied,
    #[error("channel history request throttled")]
    Throttled,
    #[error("channel history redirect refused")]
    Redirect,
    #[error("channel history page exceeds its limit")]
    Limit,
    #[error("invalid channel history response")]
    InvalidResponse,
}

/// The exact validated opaque continuation, never formatted through Debug.
pub struct ChannelHistoryCursor {
    url: url::Url,
}

impl ChannelHistoryCursor {
    pub fn parse(team: &str, channel: &str, link: &str) -> Result<Self, ChannelHistoryError> {
        if !link.is_ascii()
            || !channel_history_collection_matches(team, channel, link)
            || link.as_bytes().windows(3).any(|bytes| {
                bytes[0] == b'%'
                    && std::str::from_utf8(&bytes[1..])
                        .ok()
                        .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                        .is_some_and(|byte| byte.is_ascii_control())
            })
        {
            return Err(ChannelHistoryError::InvalidCursor);
        }
        let url = url::Url::parse(link).map_err(|_| ChannelHistoryError::InvalidCursor)?;
        if url.as_str() != link {
            return Err(ChannelHistoryError::InvalidCursor);
        }
        Ok(Self { url })
    }

    /// The opaque continuation for internal synchronization state. Never log it.
    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }

    /// Compare positions within the same already pinned channel collection.
    /// Escape variations, numeric spellings and query presentation do not
    /// turn a previously seen position into a new one.
    pub fn equivalent_position(&self, other: &Self) -> bool {
        continuation_position(&self.url)
            .zip(continuation_position(&other.url))
            .is_some_and(|(left, right)| left == right)
    }
}

const MAX_CHANNEL_HISTORY_LINK_BYTES: usize = 16 * 1024;

fn valid_percent_escapes(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    !bytes.iter().enumerate().any(|(i, b)| {
        *b == b'%'
            && !bytes
                .get(i + 1..i + 3)
                .is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit))
    })
}

fn decoded_bytes(raw: &str) -> Option<Vec<u8>> {
    if !valid_percent_escapes(raw) {
        return None;
    }
    let mut bytes = Vec::with_capacity(raw.len());
    let mut input = raw.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let hi = (input.next()? as char).to_digit(16)? as u8;
            let lo = (input.next()? as char).to_digit(16)? as u8;
            bytes.push((hi << 4) | lo);
        } else {
            bytes.push(byte);
        }
    }
    Some(bytes)
}

#[derive(PartialEq, Eq)]
enum Position {
    Skip(u64),
    Token(Vec<u8>),
}

fn continuation_position(url: &url::Url) -> Option<Position> {
    for pair in url.query()?.split('&') {
        let (key, value) = pair.split_once('=')?;
        let key = decoded_segment(key)?;
        match key
            .strip_prefix('$')
            .unwrap_or(&key)
            .to_ascii_lowercase()
            .as_str()
        {
            "skip" => return Some(Position::Skip(value.parse().ok()?)),
            "skiptoken" => return Some(Position::Token(decoded_bytes(value)?)),
            _ => {}
        }
    }
    None
}

fn decoded_segment(raw: &str) -> Option<String> {
    let bytes = decoded_bytes(raw)?;
    let decoded = String::from_utf8(bytes).ok()?;
    if decoded.is_empty()
        || matches!(decoded.as_str(), "." | "..")
        || decoded.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '%' | '?' | '#')
        })
    {
        return None;
    }
    Some(decoded)
}

/// The Graph channel message continuation is an opaque service cursor, not
/// authority to access another collection. Compare decoded team/channel
/// identities, preserving exactly the original URL/token when accepted.
pub fn channel_history_collection_matches(team: &str, channel: &str, link: &str) -> bool {
    if link.len() > MAX_CHANNEL_HISTORY_LINK_BYTES
        || link.contains(['#', '\\'])
        || link.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let Some((path, query)) = link
        .strip_prefix(GRAPH)
        .and_then(|s| s.strip_prefix("/v1.0/"))
        .and_then(|s| s.split_once('?'))
    else {
        return false;
    };
    let parts: Vec<_> = path.split('/').collect();
    if !matches!(parts.as_slice(), ["teams", t, "channels", c, "messages"] if decoded_segment(t).as_deref()==Some(team) && decoded_segment(c).as_deref()==Some(channel))
    {
        return false;
    }
    let mut keys = std::collections::HashSet::new();
    let mut continuation = false;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        let Some(key) = decoded_segment(key) else {
            return false;
        };
        let key = key.strip_prefix('$').unwrap_or(&key).to_ascii_lowercase();
        if key.is_empty()
            || !keys.insert(key.clone())
            || value.is_empty()
            || !valid_percent_escapes(value)
        {
            return false;
        }
        match key.as_str() {
            "skiptoken" => {
                if continuation {
                    return false;
                }
                continuation = true;
            }
            // Some service builds preserve a numeric cursor. It still cannot
            // change the already checked channel or request another expansion.
            "skip" => {
                if continuation
                    || !value.bytes().all(|b| b.is_ascii_digit())
                    || value.parse::<u64>().is_err()
                {
                    return false;
                }
                continuation = true;
            }
            "top" => {
                if !value.bytes().all(|b| b.is_ascii_digit())
                    || !value
                        .parse::<usize>()
                        .ok()
                        .is_some_and(|n| (1..=MAX_ROOTS).contains(&n))
                {
                    return false;
                }
            }
            "expand" => {
                if decoded_segment(value).as_deref() != Some("replies") {
                    return false;
                }
            }
            _ => return false,
        }
    }
    continuation
}

fn single_header(
    headers: &HeaderMap,
    key: reqwest::header::HeaderName,
) -> Result<Option<&str>, ChannelHistoryError> {
    let values = headers.get_all(key);
    let mut iter = values.iter();
    let value = iter
        .next()
        .map(|v| v.to_str().map_err(|_| ChannelHistoryError::InvalidResponse))
        .transpose()?;
    if iter.next().is_some() {
        return Err(ChannelHistoryError::InvalidResponse);
    }
    Ok(value)
}

fn declared_length(headers: &HeaderMap) -> Result<Option<usize>, ChannelHistoryError> {
    if headers.contains_key(CONTENT_RANGE)
        || single_header(headers, CONTENT_ENCODING)?
            .is_some_and(|value| !value.eq_ignore_ascii_case("identity"))
    {
        return Err(ChannelHistoryError::InvalidResponse);
    }
    let Some(length) = single_header(headers, CONTENT_LENGTH)? else {
        return Ok(None);
    };
    if length.is_empty() || !length.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ChannelHistoryError::InvalidResponse);
    }
    let length = length
        .parse::<usize>()
        .map_err(|_| ChannelHistoryError::Limit)?;
    if length > MAX_PAGE_BYTES {
        return Err(ChannelHistoryError::Limit);
    }
    Ok(Some(length))
}

fn ensure_current(current: &impl Fn() -> bool) -> Result<(), ChannelHistoryError> {
    if current() {
        Ok(())
    } else {
        Err(ChannelHistoryError::Stopped)
    }
}

/// Bound the entire read, including native token lookup and a stalled
/// response. Dropping the losing future stops it; no retry or fallback.
pub(crate) async fn bounded<T>(
    current: impl Fn() -> bool,
    read: impl std::future::Future<Output = Result<T, ChannelHistoryError>>,
) -> Result<T, ChannelHistoryError> {
    let cancel = async {
        while current() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        biased;
        _ = cancel => Err(ChannelHistoryError::Stopped),
        result = tokio::time::timeout(HISTORY_TIMEOUT, read) => {
            result.unwrap_or(Err(ChannelHistoryError::Limit))
        }
    }
}

/// Only the typed cursor constructed above can reach this reader from Session.
pub(crate) async fn read(
    client: &reqwest::Client,
    cursor: &ChannelHistoryCursor,
    token: &str,
    current: impl Fn() -> bool,
) -> Result<Value, ChannelHistoryError> {
    read_response(client, cursor.as_str(), token, current).await
}

async fn read_response(
    client: &reqwest::Client,
    exact_url: &str,
    token: &str,
    current: impl Fn() -> bool,
) -> Result<Value, ChannelHistoryError> {
    ensure_current(&current)?;
    let mut response = client
        .get(exact_url)
        .bearer_auth(token)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .header(CACHE_CONTROL, "no-store")
        .send()
        .await
        .map_err(|_| ChannelHistoryError::Unavailable)?;
    ensure_current(&current)?;
    match response.status().as_u16() {
        200 => {}
        300..=399 => return Err(ChannelHistoryError::Redirect),
        401 => return Err(ChannelHistoryError::Unauthorized),
        403 => return Err(ChannelHistoryError::Denied),
        429 => return Err(ChannelHistoryError::Throttled),
        _ => return Err(ChannelHistoryError::Unavailable),
    }
    let declared = declared_length(response.headers())?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ChannelHistoryError::Unavailable)?
    {
        ensure_current(&current)?;
        if chunk.len() > MAX_PAGE_BYTES.saturating_sub(bytes.len()) {
            return Err(ChannelHistoryError::Limit);
        }
        bytes.extend_from_slice(&chunk);
    }
    if declared.is_some_and(|length| length != bytes.len()) {
        return Err(ChannelHistoryError::InvalidResponse);
    }
    ensure_current(&current)?;
    let page = serde_json::from_slice(&bytes).map_err(|_| ChannelHistoryError::InvalidResponse)?;
    ensure_current(&current)?;
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const TEAM: &str = "team-123";
    const CHANNEL: &str = "19:abc@thread.tacv2";
    const ROOT: &str =
        "https://graph.microsoft.com/v1.0/teams/team-123/channels/19%3Aabc%40thread.tacv2/messages";

    #[test]
    fn strict_channel_history_cursor_pins_exact_collection_and_bytes() {
        let link = format!("{ROOT}?%24skiptoken=a%2Bb%3D&$top=50&$expand=replies");
        let cursor = ChannelHistoryCursor::parse(TEAM, CHANNEL, &link).unwrap();
        assert_eq!(cursor.as_str(), link);
        for bad in [
            link.replace("team-123", "team-456"),
            link.replace("19%3Aabc", "19%3Aother"),
            link.replace("graph.microsoft.com", "graph.microsoft.com:443"),
            link.replace("graph.microsoft.com", "graph.microsoft.com@evil.test"),
            link.replace("/v1.0/", "/beta/"),
            link.replace("/teams/", "/teams/../teams/"),
            format!("{ROOT}?$skiptoken=%ZZ"),
            format!("{ROOT}?$skiptoken=%0a"),
            format!("{ROOT}?$skiptoken=a&$skiptoken=b"),
            format!("{ROOT}?$skiptoken=a&$expand=attachments"),
            format!("{ROOT}?$skiptoken=a#fragment"),
            format!("{ROOT}?$skiptoken=é"),
        ] {
            assert!(matches!(
                ChannelHistoryCursor::parse(TEAM, CHANNEL, &bad),
                Err(ChannelHistoryError::InvalidCursor)
            ));
        }
    }

    async fn serve_once(answer: String) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/page", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
                assert!(head.len() < 16384);
            }
            socket.write_all(answer.as_bytes()).await.unwrap();
            drop(socket);
            // No redirect or status retry may reach this server again.
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
            String::from_utf8(head).unwrap()
        });
        (url, task)
    }

    #[test]
    fn strict_channel_history_equivalent_opaque_positions() {
        let cursor = |query: &str| {
            ChannelHistoryCursor::parse(TEAM, CHANNEL, &format!("{ROOT}?{query}")).unwrap()
        };
        assert!(
            cursor("$skiptoken=first&$top=20").equivalent_position(&cursor("%24skiptoken=%66irst"))
        );
        assert!(cursor("$skiptoken=a%2Bb").equivalent_position(&cursor("$skiptoken=a+b")));
        assert!(cursor("$skip=01").equivalent_position(&cursor("$skip=1&$expand=replies")));
        assert!(!cursor("$skiptoken=first").equivalent_position(&cursor("$skiptoken=second")));
    }

    #[tokio::test]
    async fn strict_channel_history_transport_exact_get_and_statuses() {
        let client = crate::strict_content::client().unwrap();
        let body = r#"{"value":[]}"#;
        let (url, task) = serve_once(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
        )).await;
        let page = read_response(&client, &url, "synthetic-token", || true)
            .await
            .unwrap();
        assert_eq!(page, serde_json::json!({"value":[]}));
        let head = task.await.unwrap().to_ascii_lowercase();
        assert!(head.starts_with("get /page http/1.1\r\n"));
        assert!(head.contains("authorization: bearer synthetic-token\r\n"));
        assert!(head.contains("accept-encoding: identity\r\n"));
        assert!(!head.contains("cookie:") && !head.contains("referer:"));

        for (status, error) in [
            ("302 Found", ChannelHistoryError::Redirect),
            ("401 Unauthorized", ChannelHistoryError::Unauthorized),
            ("403 Forbidden", ChannelHistoryError::Denied),
            ("429 Too Many Requests", ChannelHistoryError::Throttled),
            ("503 Unavailable", ChannelHistoryError::Unavailable),
        ] {
            let (url, task) = serve_once(format!(
                "HTTP/1.1 {status}\r\nLocation: /must-not-follow\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )).await;
            assert_eq!(
                read_response(&client, &url, "synthetic-token", || true).await,
                Err(error)
            );
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn strict_channel_history_bounds_and_rejects_nonidentity() {
        let client = crate::strict_content::client().unwrap();
        for (header, expected) in [
            (
                format!("Content-Length: {}\r\n", MAX_PAGE_BYTES + 1),
                ChannelHistoryError::Limit,
            ),
            (
                "Content-Length: 0\r\nContent-Encoding: gzip\r\n".to_owned(),
                ChannelHistoryError::InvalidResponse,
            ),
            (
                "Content-Length: 0\r\nContent-Range: bytes 0-1/2\r\n".to_owned(),
                ChannelHistoryError::InvalidResponse,
            ),
        ] {
            let (url, task) = serve_once(format!(
                "HTTP/1.1 200 OK\r\n{header}Connection: close\r\n\r\n"
            ))
            .await;
            assert_eq!(
                read_response(&client, &url, "synthetic-token", || true).await,
                Err(expected)
            );
            task.await.unwrap();
        }
        let (url, task) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n???".into(),
        )
        .await;
        assert_eq!(
            read_response(&client, &url, "synthetic-token", || true).await,
            Err(ChannelHistoryError::InvalidResponse)
        );
        task.await.unwrap();
        assert_eq!(
            read_response(&client, "http://127.0.0.1:1/", "synthetic-token", || false).await,
            Err(ChannelHistoryError::Stopped)
        );
    }
    #[tokio::test]
    async fn strict_channel_history_bounds_chunked_response_without_length() {
        let client = crate::strict_content::client().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/page", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
                assert!(head.len() < 16384);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..=MAX_PAGE_BYTES / chunk.len() {
                if socket
                    .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                    .await
                    .is_err()
                    || socket.write_all(&chunk).await.is_err()
                    || socket.write_all(b"\r\n").await.is_err()
                {
                    return;
                }
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
        });
        assert_eq!(
            read_response(&client, &url, "synthetic-token", || true).await,
            Err(ChannelHistoryError::Limit)
        );
        task.await.unwrap();
    }
    #[tokio::test]
    async fn strict_channel_history_cancels_stalled_headers_and_body() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for start_body in [false, true] {
            let client = crate::strict_content::client().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/page", listener.local_addr().unwrap());
            let (signal, observed) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(socket.read_u8().await.unwrap());
                    assert!(head.len() < 16384);
                }
                if start_body {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"value\":").await.unwrap();
                }
                signal.send(()).unwrap();
                // Never finish the header or body. The caller must stop
                // without waiting for the ordinary request timeout.
                std::future::pending::<()>().await;
                drop(socket);
            });
            let current = AtomicBool::new(true);
            let is_current = || current.load(Ordering::Acquire);
            let cancel = async {
                observed.await.unwrap();
                current.store(false, Ordering::Release);
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(
                    bounded(
                        is_current,
                        read_response(&client, &url, "synthetic-token", is_current)
                    ),
                    cancel
                )
            })
            .await
            .expect("cancel promptly");
            assert_eq!(result, Err(ChannelHistoryError::Stopped));
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn strict_channel_history_total_deadline_includes_pending_token() {
        let read = std::future::pending::<Result<Value, ChannelHistoryError>>();
        let started = tokio::time::Instant::now();
        assert_eq!(
            bounded(|| true, read).await,
            Err(ChannelHistoryError::Limit)
        );
        assert_eq!(started.elapsed(), HISTORY_TIMEOUT);
    }
}
