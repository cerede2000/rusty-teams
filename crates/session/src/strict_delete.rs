//! One-shot native transport for a separately confirmed conditional deletion.
//! The caller verifies the exact item and owns selection/session cancellation.
use std::time::Duration;

use crate::scope::GRAPH;
use reqwest::header::{ACCEPT, IF_MATCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrictDeleteOutcome {
    /// No DELETE was dispatched.
    NotSubmitted,
    /// The service responded with the documented 204 status.
    Deleted,
    /// A definitive refusal, without an untrusted response body.
    Refused(u16),
    /// Dispatch occurred but the deletion cannot be confirmed. Never replay.
    Unconfirmed,
}

pub(crate) fn path_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'!' | b'-' | b'_'))
}

pub(crate) fn valid_etag(etag: &str) -> bool {
    // Exactly one strong entity tag. No wildcard, weak validator, or list.
    // SharePoint's quoted opaque value may contain a comma.
    etag.len() <= 1024
        && etag
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .is_some_and(|inner| {
                !inner.is_empty()
                    && inner
                        .bytes()
                        .all(|b| (0x21..=0x7e).contains(&b) && b != b'"')
            })
}

pub(crate) fn client() -> Option<reqwest::Client> {
    crate::native::ensure_crypto_provider();
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .referer(false)
        .build()
        .ok()
}

fn item_url(drive: &str, item: &str) -> String {
    format!("{GRAPH}/v1.0/drives/{drive}/items/{item}")
}

pub(crate) async fn submit(
    client: &reqwest::Client,
    drive: &str,
    item: &str,
    etag: &str,
    token: &str,
) -> StrictDeleteOutcome {
    if !path_id(drive) || !path_id(item) || !valid_etag(etag) {
        return StrictDeleteOutcome::NotSubmitted;
    }
    submit_to(client, &item_url(drive, item), etag, token).await
}

async fn submit_to(
    client: &reqwest::Client,
    url: &str,
    etag: &str,
    token: &str,
) -> StrictDeleteOutcome {
    // No arbitrary caller headers, query options, bypass lock headers, or
    // permanentDelete action. Never inspect or propagate a raw response body.
    let response = client
        .delete(url)
        .bearer_auth(token)
        .header(ACCEPT, "application/json")
        .header(IF_MATCH, etag)
        .send()
        .await;
    match response.map(|r| r.status().as_u16()) {
        Ok(204) => StrictDeleteOutcome::Deleted,
        Ok(status @ (403 | 404 | 412)) => StrictDeleteOutcome::Refused(status),
        _ => StrictDeleteOutcome::Unconfirmed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn strict_delete_uses_only_exact_graph_item_and_one_strong_tag() {
        assert_eq!(
            item_url("b!drive", "01ITEM"),
            format!("{GRAPH}/v1.0/drives/b!drive/items/01ITEM")
        );
        assert!(path_id("b!drive_-12"));
        for bad in ["", "/", "../id", "%2f", "item?x", "item#x", "a b", "é"] {
            assert!(!path_id(bad), "{bad}");
        }
        assert!(valid_etag("\"{535A},1\""));
        for bad in [
            "",
            "*",
            "W/\"weak\"",
            "plain",
            "\"one\",\"two\"",
            "\"one\", \"two\"",
            "\"\r\n\"",
            "\"\"",
        ] {
            assert!(!valid_etag(bad), "{bad:?}");
        }
    }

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
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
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

    #[tokio::test]
    async fn strict_delete_sends_one_conditional_delete_and_only_counts_204() {
        for (status, headers, expected) in [
            ("204 No Content", "", StrictDeleteOutcome::Deleted),
            (
                "412 Precondition Failed",
                "",
                StrictDeleteOutcome::Refused(412),
            ),
            ("403 Forbidden", "", StrictDeleteOutcome::Refused(403)),
            ("404 Not Found", "", StrictDeleteOutcome::Refused(404)),
            ("202 Accepted", "", StrictDeleteOutcome::Unconfirmed),
            ("200 OK", "", StrictDeleteOutcome::Unconfirmed),
            (
                "307 Temporary Redirect",
                "Location: /other\r\n",
                StrictDeleteOutcome::Unconfirmed,
            ),
            ("401 Unauthorized", "", StrictDeleteOutcome::Unconfirmed),
            (
                "429 Too Many Requests",
                "Retry-After: 0\r\n",
                StrictDeleteOutcome::Unconfirmed,
            ),
            (
                "503 Service Unavailable",
                "",
                StrictDeleteOutcome::Unconfirmed,
            ),
        ] {
            let wire = format!(
                "HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let (url, request) = fixture(wire).await;
            assert_eq!(
                submit_to(&client().unwrap(), &url, "\"version,1\"", "synthetic-token").await,
                expected
            );
            let request = request.await.unwrap().to_ascii_lowercase();
            assert!(request.starts_with("delete /test http/"));
            assert!(request.contains("if-match: \"version,1\"\r\n"));
            assert!(request.contains("authorization: bearer synthetic-token\r\n"));
            assert!(!request.contains("prefer:"));
            assert!(!request.contains("cookie:"));
            assert!(!request.contains("referer:"));
            assert!(request.ends_with("\r\n\r\n"));
        }
    }

    #[tokio::test]
    async fn strict_delete_lost_response_is_not_replayed() {
        let (url, request) = fixture(String::new()).await;
        assert_eq!(
            submit_to(&client().unwrap(), &url, "\"version\"", "synthetic-token").await,
            StrictDeleteOutcome::Unconfirmed
        );
        assert!(request.await.unwrap().starts_with("DELETE "));
    }
}
