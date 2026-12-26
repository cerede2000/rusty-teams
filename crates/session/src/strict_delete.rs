//! One-shot native transport for a separately confirmed conditional deletion.
//! The caller verifies the exact item and owns selection/session cancellation.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::Session;
use crate::scope::GRAPH;
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    IF_MATCH,
};
use serde_json::Value;
use tokio::time::{Instant, timeout_at};

const MAX_PRECHECK_BYTES: usize = 1024 * 1024;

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

/// Exact original selection supplied by the Graph library layer. No URL,
/// token, remote body, or request destination can be supplied.
pub struct VerifiedLibraryDelete<'a> {
    pub drive: &'a str,
    pub parent: &'a str,
    pub item: &'a str,
    pub name: &'a str,
    pub e_tag: &'a str,
    /// Only a folder observed empty at selection may enter the mixed batch.
    pub observed_empty_folder: bool,
}

impl VerifiedLibraryDelete<'_> {
    pub(crate) fn valid(&self) -> bool {
        [self.drive, self.parent, self.item]
            .into_iter()
            .all(path_id)
            && self.parent != self.item
            && !self.name.trim().is_empty()
            && valid_etag(self.e_tag)
    }
}

fn current(session: &Session, expected: (u64, u64), stopped: &AtomicBool) -> bool {
    !stopped.load(Ordering::Acquire) && !session.is_revoked() && session.cache_key() == expected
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
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .build()
        .ok()
}

fn item_url(drive: &str, item: &str) -> String {
    format!("{GRAPH}/v1.0/drives/{drive}/items/{item}")
}

fn exact_metadata(expected: &VerifiedLibraryDelete<'_>, raw: &Value) -> bool {
    if !expected.valid()
        || ["package", "remoteItem", "root", "deleted"]
            .into_iter()
            .any(|key| raw.get(key).is_some_and(|value| !value.is_null()))
    {
        return false;
    }
    let file = raw.get("file");
    let folder = raw.get("folder");
    let ordinary = if expected.observed_empty_folder {
        // Require an explicit numeric zero; a missing count is not empty.
        file.is_none_or(Value::is_null)
            && folder.is_some_and(|value| {
                value.is_object() && value.get("childCount").and_then(Value::as_u64) == Some(0)
            })
    } else {
        folder.is_none_or(Value::is_null) && file.is_some_and(Value::is_object)
    };
    ordinary
        && raw.get("id").and_then(Value::as_str) == Some(expected.item)
        && raw.get("name").and_then(Value::as_str) == Some(expected.name)
        && raw.get("eTag").and_then(Value::as_str) == Some(expected.e_tag)
        && raw
            .pointer("/parentReference/driveId")
            .and_then(Value::as_str)
            == Some(expected.drive)
        && raw.pointer("/parentReference/id").and_then(Value::as_str) == Some(expected.parent)
}

fn exact_empty_page(raw: &Value) -> bool {
    raw.get("value")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
        && raw.get("@odata.nextLink").is_none_or(Value::is_null)
}

fn single_header(
    headers: &reqwest::header::HeaderMap,
    key: reqwest::header::HeaderName,
) -> Option<Option<&str>> {
    let values = headers.get_all(key);
    let mut iter = values.iter();
    let value = match iter.next() {
        Some(value) => Some(value.to_str().ok()?),
        None => None,
    };
    if iter.next().is_some() {
        return None;
    }
    Some(value)
}

async fn precheck(
    client: &reqwest::Client,
    session: &Session,
    key: (u64, u64),
    url: &str,
    token: &str,
    stopped: &AtomicBool,
) -> Result<Value, StrictDeleteOutcome> {
    let refused = StrictDeleteOutcome::NotSubmitted;
    if !current(session, key, stopped) {
        return Err(refused);
    }
    let mut response = client
        .get(url)
        .bearer_auth(token)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .header(CACHE_CONTROL, "no-store")
        .send()
        .await
        .map_err(|_| refused)?;
    if !current(session, key, stopped) {
        return Err(refused);
    }
    match response.status().as_u16() {
        200 => {}
        status @ (403 | 404 | 412) => return Err(StrictDeleteOutcome::Refused(status)),
        _ => return Err(refused),
    }
    let headers = response.headers();
    if headers.contains_key(CONTENT_RANGE)
        || single_header(headers, CONTENT_ENCODING)
            .ok_or(refused)?
            .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
    {
        return Err(refused);
    }
    if let Some(length) = single_header(headers, CONTENT_LENGTH).ok_or(refused)? {
        if length.is_empty()
            || !length.bytes().all(|b| b.is_ascii_digit())
            || length
                .parse::<usize>()
                .ok()
                .is_none_or(|n| n > MAX_PRECHECK_BYTES)
        {
            return Err(refused);
        }
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| refused)? {
        if !current(session, key, stopped)
            || chunk.len() > MAX_PRECHECK_BYTES.saturating_sub(bytes.len())
        {
            return Err(refused);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !current(session, key, stopped) {
        return Err(refused);
    }
    serde_json::from_slice(&bytes).map_err(|_| refused)
}

async fn verify_selection(
    client: &reqwest::Client,
    session: &Session,
    key: (u64, u64),
    expected: &VerifiedLibraryDelete<'_>,
    token: &str,
    stopped: &AtomicBool,
    metadata: &str,
    children: &str,
) -> Result<(), StrictDeleteOutcome> {
    if !exact_metadata(
        expected,
        &precheck(client, session, key, metadata, token, stopped).await?,
    ) {
        return Err(StrictDeleteOutcome::NotSubmitted);
    }
    if expected.observed_empty_folder {
        // Confirm observed-empty independently and re-observe the same eTag
        // after that check. No recursion. This is not an atomic emptiness or
        // permission-visibility guarantee; the confirmation must disclose it.
        if !exact_empty_page(&precheck(client, session, key, children, token, stopped).await?)
            || !exact_metadata(
                expected,
                &precheck(client, session, key, metadata, token, stopped).await?,
            )
        {
            return Err(StrictDeleteOutcome::NotSubmitted);
        }
    }
    Ok(())
}

pub(crate) async fn submit_verified(
    client: &reqwest::Client,
    session: &Session,
    key: (u64, u64),
    expected: &VerifiedLibraryDelete<'_>,
    token: &str,
    stopped: &AtomicBool,
    deadline: Instant,
) -> StrictDeleteOutcome {
    if !expected.valid() {
        return StrictDeleteOutcome::NotSubmitted;
    }
    let item = item_url(expected.drive, expected.item);
    let metadata = format!(
        "{item}?$select=id,name,eTag,file,folder,package,remoteItem,root,deleted,parentReference"
    );
    let children = format!("{item}/children?$top=1&$select=id");
    submit_verified_to(
        client, session, key, expected, token, stopped, deadline, &metadata, &children, &item,
    )
    .await
}

async fn submit_verified_to(
    client: &reqwest::Client,
    session: &Session,
    key: (u64, u64),
    expected: &VerifiedLibraryDelete<'_>,
    token: &str,
    stopped: &AtomicBool,
    deadline: Instant,
    metadata: &str,
    children: &str,
    target: &str,
) -> StrictDeleteOutcome {
    if !expected.valid() || !current(session, key, stopped) {
        return StrictDeleteOutcome::NotSubmitted;
    }
    match timeout_at(
        deadline,
        verify_selection(
            client, session, key, expected, token, stopped, metadata, children,
        ),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(outcome)) => return outcome,
        Err(_) => return StrictDeleteOutcome::NotSubmitted,
    }
    if !current(session, key, stopped) || Instant::now() >= deadline {
        return StrictDeleteOutcome::NotSubmitted;
    }
    // Once dispatched the result is authoritative, even if cancellation
    // occurs while waiting for the server. No conditional DELETE retry.
    submit_to(client, target, expected.e_tag, token).await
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
    fn folder_expected() -> VerifiedLibraryDelete<'static> {
        VerifiedLibraryDelete {
            drive: "drive",
            parent: "parent",
            item: "item",
            name: "Folder",
            e_tag: "\"version,1\"",
            observed_empty_folder: true,
        }
    }

    fn folder_raw() -> Value {
        serde_json::json!({
            "id": "item", "name": "Folder", "eTag": "\"version,1\"",
            "parentReference": { "driveId": "drive", "id": "parent" },
            "folder": {"childCount": 0}
        })
    }

    #[test]
    fn strict_delete_exact_observation_rejects_nonempty_unknown_and_alias() {
        let expected = folder_expected();
        let raw = folder_raw();
        assert!(exact_metadata(&expected, &raw));
        for (field, value) in [
            ("folder", serde_json::json!({})),
            ("folder", serde_json::json!({"childCount": 1})),
            ("folder", serde_json::json!({"childCount":"0"})),
            ("folder", serde_json::json!(null)),
            ("file", serde_json::json!({})),
            ("remoteItem", serde_json::json!({})),
            ("root", serde_json::json!({})),
            ("deleted", serde_json::json!({})),
            ("package", serde_json::json!({})),
            ("id", serde_json::json!("another")),
            ("name", serde_json::json!("Other")),
            ("eTag", serde_json::json!("\"changed\"")),
            (
                "parentReference",
                serde_json::json!({"driveId":"other","id":"parent"}),
            ),
            (
                "parentReference",
                serde_json::json!({"driveId":"drive","id":"wrong"}),
            ),
        ] {
            let mut changed = raw.clone();
            changed[field] = value;
            assert!(!exact_metadata(&expected, &changed), "{field}");
        }
        let file = VerifiedLibraryDelete {
            observed_empty_folder: false,
            ..folder_expected()
        };
        let mut file_raw = raw.clone();
        file_raw["file"] = serde_json::json!({});
        assert!(!exact_metadata(&file, &file_raw));
        file_raw["folder"] = Value::Null;
        assert!(exact_metadata(&file, &file_raw));
        file_raw["file"] = Value::Null;
        assert!(!exact_metadata(&file, &file_raw));
        assert!(exact_empty_page(&serde_json::json!({"value":[]})));
        for unexpected in [
            serde_json::json!({}),
            serde_json::json!({"value":null}),
            serde_json::json!({"value":[{"id":"child"}]}),
            serde_json::json!({"value":[],"@odata.nextLink":"next"}),
            serde_json::json!({"value":[],"@odata.nextLink":""}),
        ] {
            assert!(!exact_empty_page(&unexpected));
        }
    }

    fn json_response(value: Value) -> String {
        let body = value.to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    async fn scripted(
        steps: Vec<(&'static str, String, bool)>,
        stopped: std::sync::Arc<AtomicBool>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let exchange = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (method_path, response, cancel) in steps {
                let (mut stream, _) =
                    tokio::time::timeout(Duration::from_secs(5), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8(request).unwrap();
                assert!(request.starts_with(method_path));
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains("authorization: bearer synthetic-token")
                );
                if cancel {
                    stopped.store(true, Ordering::Release);
                }
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
                seen.push(request);
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(150), listener.accept())
                    .await
                    .is_err()
            );
            seen
        });
        (format!("http://{addr}"), exchange)
    }

    async fn test_session() -> Session {
        Session::with_transport(
            crate::test_tab::ScriptedTab::answering(vec![]),
            crate::SessionConfig::default(),
        )
        .await
        .unwrap()
    }

    async fn execute_script(
        base: &str,
        session: &Session,
        stopped: &AtomicBool,
        expected: &VerifiedLibraryDelete<'_>,
    ) -> StrictDeleteOutcome {
        submit_verified_to(
            &client().unwrap(),
            session,
            session.cache_key(),
            expected,
            "synthetic-token",
            stopped,
            Instant::now() + Duration::from_secs(10),
            &format!("{base}/metadata"),
            &format!("{base}/children"),
            &format!("{base}/item"),
        )
        .await
    }

    #[tokio::test]
    async fn strict_delete_folder_observes_metadata_children_metadata_then_actual_delete() {
        let session = test_session().await;
        let stopped = std::sync::Arc::new(AtomicBool::new(false));
        // Cancel only after the actual DELETE is on the wire; the real
        // service status is still counted, without retry or a second item.
        let (base, sent) = scripted(
            vec![
                ("GET /metadata ", json_response(folder_raw()), false),
                (
                    "GET /children ",
                    json_response(serde_json::json!({"value":[]})),
                    false,
                ),
                ("GET /metadata ", json_response(folder_raw()), false),
                (
                    "DELETE /item ",
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .into(),
                    true,
                ),
            ],
            stopped.clone(),
        )
        .await;
        assert_eq!(
            execute_script(&base, &session, &stopped, &folder_expected()).await,
            StrictDeleteOutcome::Deleted
        );
        assert!(stopped.load(Ordering::Acquire));
        let sent = sent.await.unwrap();
        assert_eq!(sent.len(), 4);
        for read in &sent[..3] {
            assert!(!read.to_ascii_lowercase().contains("if-match:"));
        }
        let delete = sent[3].to_ascii_lowercase();
        assert!(delete.contains("if-match: \"version,1\"\r\n"));
        assert!(
            !delete.contains("prefer:")
                && !delete.contains("cookie:")
                && !delete.contains("referer:")
        );
    }

    #[tokio::test]
    async fn strict_delete_changed_second_observation_and_nonempty_page_do_not_dispatch() {
        let session = test_session().await;
        let stopped = std::sync::Arc::new(AtomicBool::new(false));
        let mut changed = folder_raw();
        changed["eTag"] = serde_json::json!("\"changed\"");
        let (base, sent) = scripted(
            vec![
                ("GET /metadata ", json_response(folder_raw()), false),
                (
                    "GET /children ",
                    json_response(serde_json::json!({"value":[]})),
                    false,
                ),
                ("GET /metadata ", json_response(changed), false),
            ],
            stopped.clone(),
        )
        .await;
        assert_eq!(
            execute_script(&base, &session, &stopped, &folder_expected()).await,
            StrictDeleteOutcome::NotSubmitted
        );
        assert_eq!(sent.await.unwrap().len(), 3);
        let (base, sent) = scripted(
            vec![
                ("GET /metadata ", json_response(folder_raw()), false),
                (
                    "GET /children ",
                    json_response(serde_json::json!({"value":[{"id":"child"}]})),
                    false,
                ),
            ],
            stopped.clone(),
        )
        .await;
        assert_eq!(
            execute_script(&base, &session, &stopped, &folder_expected()).await,
            StrictDeleteOutcome::NotSubmitted
        );
        assert_eq!(sent.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn strict_delete_cancel_at_each_read_and_precheck_redirect_never_dispatch() {
        let session = test_session().await;
        for stop_at in 0..3 {
            let stopped = std::sync::Arc::new(AtomicBool::new(false));
            let steps = [
                ("GET /metadata ", json_response(folder_raw()), false),
                (
                    "GET /children ",
                    json_response(serde_json::json!({"value":[]})),
                    false,
                ),
                ("GET /metadata ", json_response(folder_raw()), false),
            ];
            let selected: Vec<_> = steps
                .into_iter()
                .take(stop_at + 1)
                .enumerate()
                .map(|(index, (path, response, _))| (path, response, index == stop_at))
                .collect();
            let (base, sent) = scripted(selected, stopped.clone()).await;
            assert_eq!(
                execute_script(&base, &session, &stopped, &folder_expected()).await,
                StrictDeleteOutcome::NotSubmitted
            );
            assert!(stopped.load(Ordering::Acquire));
            assert_eq!(sent.await.unwrap().len(), stop_at + 1);
        }
        let stopped = std::sync::Arc::new(AtomicBool::new(false));
        let (base, sent) = scripted(vec![
            ("GET /metadata ", "HTTP/1.1 302 Found\r\nLocation: /wrong\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), false)
        ], stopped.clone()).await;
        assert_eq!(
            execute_script(&base, &session, &stopped, &folder_expected()).await,
            StrictDeleteOutcome::NotSubmitted
        );
        assert_eq!(sent.await.unwrap().len(), 1);
    }
}
