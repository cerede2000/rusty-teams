//! Native-only transport for a single SharePoint library copy. Ordinary Session
//! requests intentionally retain their existing retry and browser fallback paths.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::header::{ACCEPT, CACHE_CONTROL, HeaderMap, LOCATION, RETRY_AFTER};
use serde_json::{Value, json};

use crate::scope::GRAPH;
use crate::session::Session;
use crate::trusted_url::{sharepoint_copy_monitor_url, sharepoint_copy_origin};

const MAX_REPORT_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Failure before dispatch is distinct from an unknown server outcome. Once
/// dispatched, even a transport failure cannot prove the copy did not start.
pub enum CopySubmission {
    NotSubmitted,
    Unconfirmed,
    Accepted(CopyMonitor),
}

/// No URL or response body in Debug, logs, or public fields. The handle can
/// only come from the actual successful submission header and is session-bound.
pub struct CopyMonitor {
    client: reqwest::Client,
    url: String,
    session_key: (u64, u64),
    initial_retry_after: Option<Duration>,
}

/// An individual monitor response. It is not proof of completion; Graph must
/// independently verify the new item. Do not log its body.
pub struct CopyMonitorReport {
    pub status: u16,
    pub body: Value,
    pub retry_after: Option<Duration>,
}

pub(crate) fn path_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'!' | b'-' | b'_'))
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && !matches!(name, "." | "..")
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
}

pub(crate) fn valid_origin(origin: &str) -> bool {
    sharepoint_copy_origin(origin).as_deref() == Some(origin)
}

pub(crate) fn client() -> Option<reqwest::Client> {
    crate::native::ensure_crypto_provider();
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .referer(false)
        .build()
        .ok()
}

fn location(headers: &HeaderMap) -> Option<&str> {
    let locations = headers.get_all(LOCATION);
    let mut values = locations.iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() || value.is_empty() || value.contains(',') {
        return None;
    }
    Some(value)
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let retry_values = headers.get_all(RETRY_AFTER);
    let mut values = retry_values.iter();
    let value = values.next()?;
    // Unknown/date/duplicate values are deliberately too long to poll, not
    // absent. An unsupported backoff must not cause an early request.
    if values.next().is_some() {
        return Some(Duration::MAX);
    }
    Some(
        value
            .to_str()
            .ok()
            .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|value| value.parse::<u64>().ok())
            .map_or(Duration::MAX, Duration::from_secs),
    )
}

fn copy_request(drive: &str, source: &str, destination: &str, name: &str) -> (String, Value) {
    let url = format!(
        "{GRAPH}/v1.0/drives/{drive}/items/{source}/copy?@microsoft.graph.conflictBehavior=fail"
    );
    let payload = json!({
        "parentReference": {"driveId": drive, "id": destination},
        "name": name,
        "includeAllVersionHistory": false
    });
    (url, payload)
}

pub(crate) async fn submit(
    client: reqwest::Client,
    key: (u64, u64),
    drive: &str,
    source: &str,
    destination: &str,
    name: &str,
    origin: &str,
    token: &str,
) -> CopySubmission {
    let (url, payload) = copy_request(drive, source, destination, name);
    submit_to(client, key, &url, origin, token, payload).await
}

async fn submit_to(
    client: reqwest::Client,
    key: (u64, u64),
    url: &str,
    origin: &str,
    token: &str,
    payload: Value,
) -> CopySubmission {
    // No headers or body fields are accepted from the caller. Never parse the
    // body as a monitor URL, including a property called "location".
    let response = client
        .post(url)
        .bearer_auth(token)
        .header(ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(payload.to_string())
        .send()
        .await;
    let Ok(response) = response else {
        return CopySubmission::Unconfirmed;
    };
    if response.status().as_u16() != 202 {
        return CopySubmission::Unconfirmed;
    }
    let Some(url) =
        location(response.headers()).and_then(|raw| sharepoint_copy_monitor_url(origin, raw))
    else {
        return CopySubmission::Unconfirmed;
    };
    CopySubmission::Accepted(CopyMonitor {
        client,
        url,
        session_key: key,
        initial_retry_after: retry_after(response.headers()),
    })
}

impl CopyMonitor {
    /// Backoff from the submission's own HTTP header, before the first poll.
    /// Unsupported or ambiguous values signal an unbounded wait.
    pub fn initial_retry_after(&self) -> Option<Duration> {
        self.initial_retry_after
    }

    /// Exactly one anonymous monitor read. Caller owns the overall deadline
    /// and poll limit. Stopping observation does not stop the server-side copy.
    pub async fn poll(&self, session: &Session, stopped: &AtomicBool) -> Option<CopyMonitorReport> {
        if stopped.load(Ordering::Acquire)
            || session.is_revoked()
            || session.cache_key() != self.session_key
        {
            return None;
        }
        let report = monitor_once(&self.client, &self.url).await?;
        if stopped.load(Ordering::Acquire)
            || session.is_revoked()
            || session.cache_key() != self.session_key
        {
            return None;
        }
        Some(report)
    }
}

async fn monitor_once(client: &reqwest::Client, url: &str) -> Option<CopyMonitorReport> {
    // A separate request builder: no user credential, cookie, referrer,
    // arbitrary caller headers, token lookup, redirect, or page fallback.
    let mut response = client
        .get(url)
        .header(ACCEPT, "application/json")
        .header(CACHE_CONTROL, "no-store")
        .send()
        .await
        .ok()?;
    let status = response.status().as_u16();
    let retry_after = retry_after(response.headers());
    if !matches!(status, 200 | 202) {
        return Some(CopyMonitorReport {
            status,
            body: Value::Null,
            retry_after,
        });
    }
    // No automatic decompression features on this client; bound raw bytes,
    // reject invalid JSON and never include raw response or URL in errors.
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_REPORT_BYTES.saturating_sub(bytes.len()) {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let body = serde_json::from_slice(&bytes).ok()?;
    Some(CopyMonitorReport {
        status,
        body,
        retry_after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const ORIGIN: &str = "https://contoso.sharepoint.com";
    const MONITOR: &str =
        "https://contoso.sharepoint.com/_api/v2.0/monitor/4A3407B5-88FC-4504-8B21-0AABD3412717";

    async fn fixture(response: String) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let exchange = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 4096];
            loop {
                let read = stream.read(&mut buf).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buf[..read]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&request[..end]);
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            // A bounded reader may intentionally drop an oversized response.
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            assert!(
                tokio::time::timeout(Duration::from_millis(150), listener.accept())
                    .await
                    .is_err()
            );
            String::from_utf8(request).unwrap()
        });
        (format!("http://{addr}/test"), exchange)
    }

    fn response(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn strict_copy_ambiguous_retry_after_cannot_trigger_early_poll() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), None);
        headers.insert(RETRY_AFTER, HeaderValue::from_static("12"));
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(12)));
        headers.insert(RETRY_AFTER, HeaderValue::from_static("+12"));
        assert_eq!(retry_after(&headers), Some(Duration::MAX));
        headers.insert(RETRY_AFTER, HeaderValue::from_static("12"));
        headers.append(RETRY_AFTER, HeaderValue::from_static("1"));
        assert_eq!(retry_after(&headers), Some(Duration::MAX));
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert_eq!(retry_after(&headers), Some(Duration::MAX));
    }

    #[test]
    fn strict_copy_request_pins_name_and_fail_on_conflict() {
        let (url, body) = copy_request("b!drive", "source", "dest", "Rapport 2026.docx");
        assert_eq!(
            url,
            format!(
                "{GRAPH}/v1.0/drives/b!drive/items/source/copy?@microsoft.graph.conflictBehavior=fail"
            )
        );
        assert_eq!(
            body,
            json!({
                "parentReference": {"driveId": "b!drive", "id": "dest"},
                "name": "Rapport 2026.docx",
                "includeAllVersionHistory": false
            })
        );
        assert!(!valid_name("../file"));
        assert!(!valid_name("a\\b"));
        assert!(!valid_name("."));
        assert!(valid_name("Rapport 2026.docx"));
    }

    #[tokio::test]
    async fn strict_copy_uses_actual_location_not_body() {
        let (url, request) = fixture(response(
            "202 Accepted",
            &format!("Location: {MONITOR}\r\nRetry-After: 3\r\n"),
            r#"{"location":"https://attacker.invalid/monitor"}"#,
        ))
        .await;
        let result = submit_to(
            client().unwrap(),
            (1, 0),
            &url,
            ORIGIN,
            "synthetic-token",
            json!({}),
        )
        .await;
        let CopySubmission::Accepted(monitor) = result else {
            panic!("expected actual header")
        };
        assert_eq!(monitor.url, MONITOR);
        assert_eq!(monitor.initial_retry_after(), Some(Duration::from_secs(3)));
        assert!(
            request
                .await
                .unwrap()
                .to_ascii_lowercase()
                .contains("authorization: bearer synthetic-token")
        );
    }

    #[tokio::test]
    async fn strict_copy_never_retries_or_redirects_submission() {
        for (status, headers) in [
            ("202 Accepted", String::new()),
            (
                "202 Accepted",
                format!("Location: {MONITOR}\r\nLocation: {MONITOR}\r\n"),
            ),
            ("303 See Other", "Location: /other\r\n".into()),
            ("307 Temporary Redirect", "Location: /other\r\n".into()),
            ("401 Unauthorized", String::new()),
            ("429 Too Many Requests", "Retry-After: 0\r\n".into()),
            ("503 Service Unavailable", String::new()),
        ] {
            let (url, request) = fixture(response(
                status,
                &headers,
                &format!(r#"{{"location":"{MONITOR}"}}"#),
            ))
            .await;
            assert!(matches!(
                submit_to(
                    client().unwrap(),
                    (1, 0),
                    &url,
                    ORIGIN,
                    "synthetic-token",
                    json!({})
                )
                .await,
                CopySubmission::Unconfirmed
            ));
            assert!(request.await.unwrap().starts_with("POST "));
        }
    }

    #[tokio::test]
    async fn strict_copy_lost_response_is_not_replayed() {
        let (url, request) = fixture(String::new()).await;
        assert!(matches!(
            submit_to(
                client().unwrap(),
                (1, 0),
                &url,
                ORIGIN,
                "synthetic-token",
                json!({})
            )
            .await,
            CopySubmission::Unconfirmed
        ));
        assert!(request.await.unwrap().starts_with("POST "));
    }

    #[test]
    fn strict_copy_rejects_ambiguous_location() {
        let mut headers = HeaderMap::new();
        assert_eq!(location(&headers), None);
        headers.insert(LOCATION, HeaderValue::from_static(MONITOR));
        assert_eq!(location(&headers), Some(MONITOR));
        headers.append(LOCATION, HeaderValue::from_static(MONITOR));
        assert_eq!(location(&headers), None);
        headers.insert(
            LOCATION,
            HeaderValue::from_static("https://a.invalid/, https://b.invalid/"),
        );
        assert_eq!(location(&headers), None);
        headers.insert(LOCATION, HeaderValue::from_bytes(b"\xff").unwrap());
        assert_eq!(location(&headers), None);
    }

    #[tokio::test]
    async fn strict_copy_monitor_rejects_stale_session_before_network() {
        use crate::test_tab::ScriptedTab;
        let session = Session::with_transport(
            ScriptedTab::answering(vec![]),
            crate::SessionConfig::default(),
        )
        .await
        .unwrap();
        let other = session.in_tenant("other");
        let monitor = CopyMonitor {
            client: client().unwrap(),
            url: MONITOR.into(),
            session_key: session.cache_key(),
            initial_retry_after: None,
        };
        let stopped = AtomicBool::new(false);
        assert!(monitor.poll(&other, &stopped).await.is_none());
        session.end_token_cooldowns();
        assert!(monitor.poll(&session, &stopped).await.is_none());
    }

    #[tokio::test]
    async fn strict_copy_monitor_never_follows_redirects() {
        let (url, request) = fixture(response(
            "303 See Other",
            "Location: /other\r\n",
            r#"{"status":"completed","resourceId":"spoof"}"#,
        ))
        .await;
        let report = monitor_once(&client().unwrap(), &url).await.unwrap();
        assert_eq!(report.status, 303);
        assert!(report.body.is_null());
        assert!(request.await.unwrap().starts_with("GET "));
    }

    #[tokio::test]
    async fn strict_copy_monitor_is_anonymous_and_bounded() {
        let (url, request) = fixture(response(
            "202 Accepted",
            "Retry-After: 2\r\n",
            r#"{"status":"inProgress"}"#,
        ))
        .await;
        let report = monitor_once(&client().unwrap(), &url).await.unwrap();
        assert_eq!(report.status, 202);
        assert_eq!(report.retry_after, Some(Duration::from_secs(2)));
        let request = request.await.unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get "));
        for header in ["authorization:", "cookie:", "referer:"] {
            assert!(!request.contains(header));
        }
        let (url, request) =
            fixture(response("200 OK", "", &"x".repeat(MAX_REPORT_BYTES + 1))).await;
        assert!(monitor_once(&client().unwrap(), &url).await.is_none());
        request.await.unwrap();
    }
}
