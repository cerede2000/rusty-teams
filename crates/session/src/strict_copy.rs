//! Native-only transport for a single SharePoint library copy. Ordinary Session
//! requests intentionally retain their existing retry and browser fallback paths.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    HeaderMap, LOCATION, RETRY_AFTER,
};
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

/// Only a recognized monitor state leaves the native transport. Completed
/// identifies a bounded opaque item to verify, never a success or a link.
#[derive(Clone, PartialEq, Eq)]
pub enum CopyMonitorState {
    Pending,
    Completed(String),
    Conflict,
    Failed,
    Unconfirmed,
}
impl std::fmt::Debug for CopyMonitorState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => formatter.write_str("Pending"),
            Self::Completed(_) => formatter.write_str("Completed(<redacted>)"),
            Self::Conflict => formatter.write_str("Conflict"),
            Self::Failed => formatter.write_str("Failed"),
            Self::Unconfirmed => formatter.write_str("Unconfirmed"),
        }
    }
}

pub struct CopyMonitorReport {
    pub state: CopyMonitorState,
    pub retry_after: Option<Duration>,
}

/// Exact visible or verified-result metadata expectation for one ordinary
/// library item. This is not a write capability or a path lookup.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CopyItemKind<'a> {
    ListedFile { size: u64, e_tag: &'a str },
    ListedFolder { e_tag: &'a str },
    ResultFile { size: u64 },
}

#[derive(Clone, Copy)]
pub struct CopyItemExpectation<'a> {
    pub drive: &'a str,
    pub parent: &'a str,
    pub item: &'a str,
    pub name: &'a str,
    pub kind: CopyItemKind<'a>,
}

impl CopyItemExpectation<'_> {
    pub(crate) fn valid(&self) -> bool {
        [self.drive, self.parent, self.item]
            .into_iter()
            .all(path_id)
            && self.parent != self.item
            && self.name.len() <= 1024
            && valid_name(self.name)
            && match self.kind {
                CopyItemKind::ListedFile { e_tag, .. } | CopyItemKind::ListedFolder { e_tag } => {
                    e_tag.len() <= 1024
                        && !e_tag.trim().is_empty()
                        && e_tag.trim() != "*"
                        && !e_tag.chars().any(char::is_control)
                }
                CopyItemKind::ResultFile { .. } => true,
            }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyReadError {
    Unsupported,
    Stopped,
    Changed,
    Unauthorized,
    Denied,
    InvalidResponse,
    Limit,
    Unavailable,
}

impl From<crate::AccessOverviewError> for CopyReadError {
    fn from(error: crate::AccessOverviewError) -> Self {
        use crate::AccessOverviewError as E;
        match error {
            E::Unsupported => Self::Unsupported,
            E::Stopped => Self::Stopped,
            E::Changed => Self::Changed,
            E::Unauthorized => Self::Unauthorized,
            E::Denied => Self::Denied,
            E::InvalidResponse => Self::InvalidResponse,
            E::Limit => Self::Limit,
            E::Unavailable => Self::Unavailable,
        }
    }
}

pub(crate) fn valid_pair(
    source: &CopyItemExpectation<'_>,
    destination: &CopyItemExpectation<'_>,
    origin: &str,
) -> bool {
    source.valid()
        && destination.valid()
        && valid_origin(origin)
        && matches!(source.kind, CopyItemKind::ListedFile { .. })
        && matches!(destination.kind, CopyItemKind::ListedFolder { .. })
        && source.drive == destination.drive
        && source.parent == destination.parent
        && source.item != destination.item
}

/// Run both strict metadata reads after the caller has acquired its original
/// session token and write lane. Only a fresh pair matching the confirmed
/// origin may reach the one-shot POST. A final service-side ancestry/version
/// race is still possible; the copy endpoint has no such atomic precondition.
pub(crate) async fn verify_and_submit<'a, R, RF, S, SF>(
    source: &CopyItemExpectation<'a>,
    destination: &CopyItemExpectation<'a>,
    origin: &str,
    current: impl Fn() -> bool,
    mut read: R,
    submit: S,
) -> CopySubmission
where
    R: FnMut(CopyItemExpectation<'a>) -> RF,
    RF: std::future::Future<Output = std::result::Result<String, crate::AccessOverviewError>>,
    S: FnOnce() -> SF,
    SF: std::future::Future<Output = CopySubmission>,
{
    if !current() || !valid_pair(source, destination, origin) {
        return CopySubmission::NotSubmitted;
    }
    let source_origin = read(*source).await;
    if !current() || source_origin.as_deref().ok() != Some(origin) {
        return CopySubmission::NotSubmitted;
    }
    let destination_origin = read(*destination).await;
    if !current() || destination_origin.as_deref().ok() != Some(origin) {
        return CopySubmission::NotSubmitted;
    }
    let result = submit().await;
    if current() {
        result
    } else {
        CopySubmission::Unconfirmed
    }
}

const COPY_ITEM_SELECT: &str =
    "id,name,size,eTag,file,folder,package,remoteItem,root,deleted,parentReference,webUrl";

/// The only value leaving the raw metadata projector is the verified
/// commercial SharePoint tenant origin, never webUrl or downloadUrl.
fn verified_item_origin(target: &CopyItemExpectation<'_>, raw: &Value) -> Option<String> {
    if !target.valid()
        || raw.get("id").and_then(Value::as_str) != Some(target.item)
        || raw.get("name").and_then(Value::as_str) != Some(target.name)
        || raw
            .pointer("/parentReference/driveId")
            .and_then(Value::as_str)
            != Some(target.drive)
        || raw.pointer("/parentReference/id").and_then(Value::as_str) != Some(target.parent)
        || ["package", "remoteItem", "root", "deleted"]
            .iter()
            .any(|field| raw.get(*field).is_some_and(|value| !value.is_null()))
    {
        return None;
    }
    let file = raw.get("file").is_some_and(Value::is_object)
        && raw.get("folder").is_none_or(Value::is_null);
    let folder = raw.get("folder").is_some_and(Value::is_object)
        && raw.get("file").is_none_or(Value::is_null);
    let expected = match target.kind {
        CopyItemKind::ListedFile { size, e_tag } => {
            file && raw.get("size").and_then(Value::as_u64) == Some(size)
                && raw.get("eTag").and_then(Value::as_str) == Some(e_tag)
        }
        CopyItemKind::ListedFolder { e_tag } => {
            folder && raw.get("eTag").and_then(Value::as_str) == Some(e_tag)
        }
        CopyItemKind::ResultFile { size } => {
            file && raw.get("size").and_then(Value::as_u64) == Some(size)
        }
    };
    expected
        .then(|| {
            raw.get("webUrl")
                .and_then(Value::as_str)
                .and_then(sharepoint_copy_origin)
        })
        .flatten()
}

pub(crate) async fn read_item_origin(
    client: reqwest::Client,
    session: &Session,
    key: (u64, u64),
    target: &CopyItemExpectation<'_>,
    cancelled: &AtomicBool,
    token: &str,
    deadline: tokio::time::Instant,
) -> std::result::Result<String, crate::AccessOverviewError> {
    if !target.valid() {
        return Err(crate::AccessOverviewError::Changed);
    }
    let base = format!("{GRAPH}/v1.0/drives/{}/items/{}", target.drive, target.item);
    read_item_origin_from(
        &client, session, key, target, cancelled, token, deadline, &base,
    )
    .await
}

async fn read_item_origin_from(
    client: &reqwest::Client,
    session: &Session,
    key: (u64, u64),
    target: &CopyItemExpectation<'_>,
    cancelled: &AtomicBool,
    token: &str,
    deadline: tokio::time::Instant,
    base: &str,
) -> std::result::Result<String, crate::AccessOverviewError> {
    let raw = crate::strict_permissions::get_json(
        client,
        session,
        key,
        cancelled,
        deadline,
        &format!("{base}?$select={COPY_ITEM_SELECT}"),
        token,
    )
    .await?;
    verified_item_origin(target, &raw).ok_or(crate::AccessOverviewError::Changed)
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
        && name.len() <= 1024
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
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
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
        let current = || {
            !stopped.load(Ordering::Acquire)
                && !session.is_revoked()
                && session.cache_key() == self.session_key
        };
        if !current() {
            return None;
        }
        let cancelled = async {
            while current() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        // Abandon waiting locally, not the already accepted remote copy.
        let report = tokio::select! {
            biased;
            _=cancelled=>return None,
            result=monitor_once(&self.client,&self.url)=>result?,
        };
        current().then_some(report)
    }
}

fn project_monitor(status: u16, body: &Value) -> CopyMonitorState {
    if !matches!(status, 200 | 202) {
        return CopyMonitorState::Unconfirmed;
    }
    let no_error = body.get("error").is_none_or(Value::is_null);
    match body.get("status").and_then(Value::as_str) {
        Some("notStarted" | "inProgress" | "waiting") if no_error => CopyMonitorState::Pending,
        Some("completed") if no_error => body
            .get("resourceId")
            .and_then(Value::as_str)
            .filter(|id| path_id(id))
            .map(|id| CopyMonitorState::Completed(id.to_owned()))
            .unwrap_or(CopyMonitorState::Unconfirmed),
        Some("failed")
            if body.pointer("/error/code").and_then(Value::as_str) == Some("nameAlreadyExists") =>
        {
            CopyMonitorState::Conflict
        }
        Some("failed") => CopyMonitorState::Failed,
        _ => CopyMonitorState::Unconfirmed,
    }
}

async fn monitor_once(client: &reqwest::Client, url: &str) -> Option<CopyMonitorReport> {
    // Separate anonymous builder: no credential, cookie, referrer, arbitrary
    // caller headers, token lookup, redirect or page fallback.
    let mut response = client
        .get(url)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .header(CACHE_CONTROL, "no-store")
        .send()
        .await
        .ok()?;
    let status = response.status().as_u16();
    let retry_after = retry_after(response.headers());
    if !matches!(status, 200 | 202) {
        return Some(CopyMonitorReport {
            state: CopyMonitorState::Unconfirmed,
            retry_after,
        });
    }
    // Explicit no-decompression client plus strict identity and bounded raw
    // JSON; no status/error body, preauthenticated or resourceLocation URL.
    let enc = response.headers().get_all(CONTENT_ENCODING);
    let mut values = enc.iter();
    if values.next().is_some_and(|value| {
        value
            .to_str()
            .ok()
            .is_none_or(|value| !value.eq_ignore_ascii_case("identity"))
    }) || values.next().is_some()
        || response.headers().contains_key(CONTENT_RANGE)
    {
        return None;
    }
    let length = response.headers().get_all(CONTENT_LENGTH);
    let mut values = length.iter();
    if let Some(value) = values.next() {
        let declared = value
            .to_str()
            .ok()
            .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|value| value.parse::<usize>().ok())?;
        if declared > MAX_REPORT_BYTES || values.next().is_some() {
            return None;
        }
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_REPORT_BYTES.saturating_sub(bytes.len()) {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: Value = serde_json::from_slice(&bytes).ok()?;
    Some(CopyMonitorReport {
        state: project_monitor(status, &body),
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

    fn expected_file() -> CopyItemExpectation<'static> {
        CopyItemExpectation {
            drive: "b!drive",
            parent: "parent",
            item: "source",
            name: "Report.docx",
            kind: CopyItemKind::ListedFile {
                size: 42,
                e_tag: "\"v1\"",
            },
        }
    }

    fn item_metadata() -> Value {
        json!({"id":"source","name":"Report.docx","size":42,"eTag":"\"v1\"","file":{},
            "parentReference":{"driveId":"b!drive","id":"parent"},
            "webUrl":"https://contoso.sharepoint.com/sites/Team/Report.docx",
            "@microsoft.graph.downloadUrl":"https://fake.invalid/signed-secret"})
    }

    #[test]
    fn strict_copy_metadata_only_exact_ordinary_expected_item_and_origin() {
        let target = expected_file();
        let raw = item_metadata();
        assert_eq!(verified_item_origin(&target, &raw).as_deref(), Some(ORIGIN));
        for (field, value) in [
            ("id", json!("different")),
            ("name", json!("Other.docx")),
            ("size", json!(43)),
            ("eTag", json!("v2")),
            ("folder", json!({})),
            ("package", json!({})),
            ("remoteItem", json!({})),
            ("root", json!({})),
            ("deleted", json!({})),
            ("file", Value::Null),
            (
                "parentReference",
                json!({"driveId":"foreign","id":"parent"}),
            ),
            ("parentReference", json!({"driveId":"b!drive","id":"other"})),
            ("webUrl", json!("https://fake.invalid/file")),
        ] {
            let mut changed = raw.clone();
            changed[field] = value;
            assert!(verified_item_origin(&target, &changed).is_none(), "{field}");
        }
        let folder = CopyItemExpectation {
            item: "folder",
            name: "Archive",
            kind: CopyItemKind::ListedFolder { e_tag: "folder-v1" },
            ..target
        };
        let folder_raw = json!({"id":"folder","name":"Archive","folder":{},"eTag":"folder-v1","parentReference":{"driveId":"b!drive","id":"parent"},"webUrl":"https://contoso.sharepoint.com/sites/Team/Archive"});
        assert_eq!(
            verified_item_origin(&folder, &folder_raw).as_deref(),
            Some(ORIGIN)
        );
        assert!(
            verified_item_origin(
                &CopyItemExpectation {
                    kind: CopyItemKind::ListedFolder { e_tag: "*" },
                    ..folder
                },
                &folder_raw
            )
            .is_none()
        );
        let result = CopyItemExpectation {
            item: "new-id",
            parent: "folder",
            kind: CopyItemKind::ResultFile { size: 42 },
            ..target
        };
        let mut result_raw = raw.clone();
        result_raw["id"] = json!("new-id");
        result_raw["parentReference"]["id"] = json!("folder");
        result_raw["eTag"] = Value::Null;
        assert_eq!(
            verified_item_origin(&result, &result_raw).as_deref(),
            Some(ORIGIN)
        );
        assert!(
            verified_item_origin(
                &CopyItemExpectation {
                    parent: "other",
                    ..result
                },
                &result_raw
            )
            .is_none()
        );
        assert!(
            verified_item_origin(
                &CopyItemExpectation {
                    kind: CopyItemKind::ResultFile { size: 43 },
                    ..result
                },
                &result_raw
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn strict_copy_metadata_exact_native_read_only_origin_and_no_redirect() {
        let session = Session::with_transport(
            crate::test_tab::ScriptedTab::answering(vec![]),
            crate::SessionConfig::default(),
        )
        .await
        .unwrap();
        for (status, headers, raw, expected) in [
            ("200 OK", "", item_metadata(), Ok(ORIGIN.to_owned())),
            (
                "302 Found",
                "Location: https://fake.invalid/signed\r\n",
                json!({}),
                Err(crate::AccessOverviewError::Unavailable),
            ),
            (
                "200 OK",
                "",
                json!({"id":"wrong"}),
                Err(crate::AccessOverviewError::Changed),
            ),
        ] {
            let (base, request) = fixture(response(status, headers, &raw.to_string())).await;
            let target = expected_file();
            let origin = read_item_origin_from(
                &crate::strict_content::client().unwrap(),
                &session,
                session.cache_key(),
                &target,
                &AtomicBool::new(false),
                "synthetic-token",
                crate::strict_permissions::deadline(),
                &base,
            )
            .await;
            assert_eq!(origin, expected);
            let request = request.await.unwrap();
            assert!(request.starts_with(&format!("GET /test?$select={COPY_ITEM_SELECT} ")));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer synthetic-token")
            );
            assert!(!request.to_ascii_lowercase().contains("referer:"));
        }
    }

    #[tokio::test]
    async fn strict_copy_metadata_page_only_stale_or_invalid_before_token_lookup() {
        let tab = crate::test_tab::ScriptedTab::answering(vec![]);
        let session = Session::with_transport(tab.clone(), crate::SessionConfig::default())
            .await
            .unwrap();
        let target = expected_file();
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            session
                .read_library_copy_origin(session.cache_key(), &target, &cancelled)
                .await,
            Err(CopyReadError::Unsupported)
        );
        let bad = CopyItemExpectation {
            item: "../source",
            ..target
        };
        assert_eq!(
            session
                .read_library_copy_origin(session.cache_key(), &bad, &cancelled)
                .await,
            Err(CopyReadError::Changed)
        );
        let key = session.cache_key();
        session.end_token_cooldowns();
        assert_eq!(
            session
                .read_library_copy_origin(key, &target, &cancelled)
                .await,
            Err(CopyReadError::Stopped)
        );
        assert!(tab.expressions().is_empty());
    }

    #[tokio::test]
    async fn strict_copy_revalidates_both_items_before_submit_and_refuses_changed_destination() {
        use std::{
            cell::{Cell, RefCell},
            future::ready,
        };
        let source = expected_file();
        let destination = CopyItemExpectation {
            item: "folder",
            name: "Archive",
            kind: CopyItemKind::ListedFolder { e_tag: "folder-v1" },
            ..source
        };
        for scenario in [0, 1, 2, 3, 4] {
            let order = RefCell::new(Vec::new());
            let stopped = Cell::new(false);
            let result = verify_and_submit(
                &source,
                &destination,
                ORIGIN,
                || !stopped.get(),
                |target| {
                    order.borrow_mut().push(target.item);
                    if (scenario == 2 && target.item == "source")
                        || (scenario == 3 && target.item == "folder")
                    {
                        stopped.set(true);
                    }
                    ready(if scenario == 1 && target.item == "folder" {
                        Err(crate::AccessOverviewError::Changed)
                    } else if scenario == 4 && target.item == "folder" {
                        Ok("https://other.sharepoint.com".into())
                    } else {
                        Ok(ORIGIN.to_owned())
                    })
                },
                || {
                    order.borrow_mut().push("POST");
                    ready(CopySubmission::Unconfirmed)
                },
            )
            .await;
            if scenario == 0 {
                assert!(matches!(result, CopySubmission::Unconfirmed));
                assert_eq!(&*order.borrow(), &["source", "folder", "POST"]);
            } else {
                assert!(matches!(result, CopySubmission::NotSubmitted));
                assert_eq!(
                    &*order.borrow(),
                    if scenario == 2 {
                        &["source"][..]
                    } else {
                        &["source", "folder"][..]
                    }
                );
            }
        }
        let wrong = CopyItemExpectation {
            parent: "other",
            ..destination
        };
        assert!(!valid_pair(&source, &wrong, ORIGIN));
        let wrong = CopyItemExpectation {
            drive: "other",
            ..destination
        };
        assert!(!valid_pair(&source, &wrong, ORIGIN));
        let wrong = CopyItemExpectation {
            kind: CopyItemKind::ResultFile { size: 0 },
            ..destination
        };
        assert!(!valid_pair(&source, &wrong, ORIGIN));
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
        assert_eq!(report.state, CopyMonitorState::Unconfirmed);
        assert!(request.await.unwrap().starts_with("GET "));
    }

    #[test]
    fn strict_copy_monitor_projects_only_known_states_and_bounded_id() {
        assert_eq!(
            project_monitor(
                202,
                &json!({"status":"inProgress","percentageComplete":100})
            ),
            CopyMonitorState::Pending
        );
        for status in [200, 202] {
            let state = project_monitor(
                status,
                &json!({"status":"completed","resourceId":"new-id","resourceLocation":"https://fake.invalid/signed-secret"}),
            );
            assert_eq!(state, CopyMonitorState::Completed("new-id".into()));
            assert!(!format!("{state:?}").contains("new-id"));
            assert!(!format!("{state:?}").contains("secret"));
        }
        for body in [
            json!({"status":"completed","resourceId":"../escape"}),
            json!({"status":"completed","resourceId":"https://fake.invalid/secret"}),
            json!({"status":"completed","resourceId":"new-id","error":{}}),
            json!({"percentageComplete":100}),
        ] {
            assert_eq!(project_monitor(202, &body), CopyMonitorState::Unconfirmed);
        }
        assert_eq!(
            project_monitor(303, &json!({"status":"completed","resourceId":"new-id"})),
            CopyMonitorState::Unconfirmed
        );
        assert_eq!(
            project_monitor(
                200,
                &json!({"status":"failed","error":{"code":"nameAlreadyExists","message":"secret"}})
            ),
            CopyMonitorState::Conflict
        );
        assert_eq!(
            project_monitor(
                200,
                &json!({"status":"failed","error":{"message":"secret"}})
            ),
            CopyMonitorState::Failed
        );
    }

    #[tokio::test]
    async fn strict_copy_monitor_refuses_encoded_or_partial_json() {
        for headers in [
            "Content-Encoding: gzip\r\n",
            "Content-Range: bytes 0-5/100\r\n",
        ] {
            let (url, request) = fixture(response(
                "200 OK",
                headers,
                r#"{"status":"completed","resourceId":"new-id"}"#,
            ))
            .await;
            assert!(monitor_once(&client().unwrap(), &url).await.is_none());
            let request = request.await.unwrap().to_ascii_lowercase();
            assert!(request.contains("accept-encoding: identity"));
            assert!(!request.contains("authorization:"));
        }
    }

    #[tokio::test]
    async fn strict_copy_monitor_completed_returns_only_bounded_identifier() {
        let (url,request)=fixture(response("200 OK","",r#"{"status":"completed","resourceId":"new-id","resourceLocation":"https://fake.invalid/signed-secret","downloadUrl":"https://fake.invalid/another"}"#)).await;
        let result = monitor_once(&client().unwrap(), &url).await.unwrap();
        assert_eq!(result.state, CopyMonitorState::Completed("new-id".into()));
        let debug = format!("{:?}", result.state);
        assert!(!debug.contains("new-id"));
        assert!(!debug.contains("secret"));
        let request = request.await.unwrap().to_ascii_lowercase();
        assert!(!request.contains("authorization:"));
        assert!(!request.contains("cookie:"));
        assert!(!request.contains("referer:"));
    }

    #[tokio::test]
    async fn strict_copy_monitor_stops_waiting_for_stalled_response() {
        use tokio::sync::oneshot;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (started_tx, started_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let n = stream.read(&mut buffer).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&buffer[..n]);
                if request.windows(4).any(|p| p == b"\r\n\r\n") {
                    break;
                }
            }
            started_tx.send(()).unwrap();
            let closed = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buffer))
                .await
                .unwrap();
            assert!(matches!(closed, Ok(0) | Err(_)));
        });
        let session = Session::with_transport(
            crate::test_tab::ScriptedTab::answering(vec![]),
            crate::SessionConfig::default(),
        )
        .await
        .unwrap();
        let monitor = CopyMonitor {
            client: client().unwrap(),
            url: format!("http://{addr}/test"),
            session_key: session.cache_key(),
            initial_retry_after: None,
        };
        let stopped = AtomicBool::new(false);
        let cancel = async {
            tokio::time::timeout(Duration::from_secs(3), started_rx)
                .await
                .unwrap()
                .unwrap();
            stopped.store(true, Ordering::Release);
        };
        let (result, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(3), monitor.poll(&session, &stopped)),
            cancel
        );
        assert!(result.unwrap().is_none());
        server.await.unwrap();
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
        assert_eq!(report.state, CopyMonitorState::Pending);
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
