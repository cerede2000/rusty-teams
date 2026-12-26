//! Strict read-only metadata for historical versions of an ordinary channel
//! library file. Never deserialize into a type that retains an authenticated
//! URL, identity ID, content, or permission to download/restore a version.

use serde_json::Value;
use std::{collections::HashSet, sync::atomic::AtomicBool};
use tokio::time::Instant;

use crate::{
    AccessOverviewError, Session,
    scope::GRAPH,
    strict_content,
    strict_permissions::{ITEM_SELECT, check, decode, display_name, get_json, verified_file},
};

const MAX_PAGES: usize = 10;
const MAX_VERSIONS: usize = 500;
const MAX_LINK_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VersionHistoryError {
    Unsupported,
    Stopped,
    Changed,
    Unauthorized,
    Denied,
    InvalidResponse,
    Limit,
    Unavailable,
}

impl From<AccessOverviewError> for VersionHistoryError {
    fn from(error: AccessOverviewError) -> Self {
        match error {
            AccessOverviewError::Unsupported => Self::Unsupported,
            AccessOverviewError::Stopped => Self::Stopped,
            AccessOverviewError::Changed => Self::Changed,
            AccessOverviewError::Unauthorized => Self::Unauthorized,
            AccessOverviewError::Denied => Self::Denied,
            AccessOverviewError::InvalidResponse => Self::InvalidResponse,
            AccessOverviewError::Limit => Self::Limit,
            AccessOverviewError::Unavailable => Self::Unavailable,
        }
    }
}

/// Display metadata, not a version handle. Unknown/opaque version IDs never
/// leave this projection; numeric version labels are only text, not URLs.
#[derive(Clone, Eq, PartialEq)]
pub struct LibraryVersion {
    pub label: Option<String>,
    /// Restricted timestamp representation; the presentation layer parses it
    /// as RFC 3339 and treats invalid or absent dates as unknown.
    pub modified_at: Option<String>,
    pub modified_by: Option<String>,
    pub size: Option<u64>,
}

impl std::fmt::Debug for LibraryVersion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LibraryVersion")
            .field("label", &self.label)
            .field("modified_at", &self.modified_at)
            .field(
                "modified_by",
                &self.modified_by.as_ref().map(|_| "<redacted>"),
            )
            .field("size", &self.size)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryVersionHistory {
    pub versions: Vec<LibraryVersion>,
    pub truncated: bool,
}

type Result<T> = std::result::Result<T, AccessOverviewError>;

pub(crate) fn valid_target(drive: &str, parent: &str, item: &str, name: &str) -> bool {
    [drive, parent, item]
        .into_iter()
        .all(strict_content::path_id)
        && parent != item
        && !name.trim().is_empty()
        && name.len() <= 1024
        && !name.chars().any(char::is_control)
}

fn version_label(raw: &str) -> Option<String> {
    (raw.len() <= 32
        && !raw.is_empty()
        && raw.split('.').all(|segment| {
            !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit())
        }))
    .then(|| raw.to_owned())
}

fn project(raw: &Value, id: &str) -> LibraryVersion {
    let actor = raw.get("lastModifiedBy");
    let user = actor
        .and_then(|actor| actor.get("user"))
        .filter(|value| !value.is_null());
    let application = actor
        .and_then(|actor| actor.get("application"))
        .filter(|value| !value.is_null());
    let modified_by = match (user, application) {
        (Some(identity), None) | (None, Some(identity)) => display_name(identity),
        _ => None,
    };
    let modified_at = raw
        .get("lastModifiedDateTime")
        .and_then(Value::as_str)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 64
                && value.bytes().all(|byte| {
                    byte.is_ascii_digit() || matches!(byte, b'T' | b'Z' | b':' | b'+' | b'-' | b'.')
                })
        })
        .map(str::to_owned);
    let size = raw
        .get("size")
        .and_then(Value::as_u64)
        .filter(|size| *size <= i64::MAX as u64);
    LibraryVersion {
        label: version_label(id),
        modified_at,
        modified_by,
        size,
    }
}

fn same_versions_collection(drive: &str, item: &str, link: &str) -> bool {
    if link.len() > MAX_LINK_BYTES
        || !link.is_ascii()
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
    let actual = path.split('/').map(decode).collect::<Option<Vec<_>>>();
    if !matches!(actual.as_deref(), Some([a,b,c,d,e]) if a=="drives"&&b==drive&&c=="items"&&d==item&&e=="versions")
    {
        return false;
    }
    let mut keys = HashSet::new();
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        let Some(key) = decode(key) else { return false };
        if value.is_empty() || !keys.insert(key.clone()) {
            return false;
        }
        match key.as_str() {
            "$skiptoken" => {
                if !decode(value)
                    .is_some_and(|value| !value.is_empty() && !value.chars().any(char::is_control))
                {
                    return false;
                }
            }
            "$top" => {
                if !decode(value)
                    .filter(|value| value.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|value| value.parse::<usize>().ok())
                    .is_some_and(|value| (1..=MAX_VERSIONS).contains(&value))
                {
                    return false;
                }
            }
            // The documented request has no expand, ordering, or filter.
            _ => return false,
        }
    }
    keys.contains("$skiptoken")
}

pub(crate) async fn read(
    client: reqwest::Client,
    session: &Session,
    key: (u64, u64),
    drive: &str,
    parent: &str,
    item: &str,
    name: &str,
    cancelled: &AtomicBool,
    token: &str,
    deadline: Instant,
) -> Result<LibraryVersionHistory> {
    check(session, key, cancelled, deadline)?;
    if !valid_target(drive, parent, item, name) {
        return Err(AccessOverviewError::Changed);
    }
    let base = format!("{GRAPH}/v1.0/drives/{drive}/items/{item}");
    read_from(
        client, session, key, drive, parent, item, name, cancelled, token, deadline, &base,
    )
    .await
}

async fn read_from(
    client: reqwest::Client,
    session: &Session,
    key: (u64, u64),
    drive: &str,
    parent: &str,
    item: &str,
    name: &str,
    cancelled: &AtomicBool,
    token: &str,
    deadline: Instant,
    base: &str,
) -> Result<LibraryVersionHistory> {
    let metadata_url = format!("{base}?$select={ITEM_SELECT}");
    let metadata = get_json(
        &client,
        session,
        key,
        cancelled,
        deadline,
        &metadata_url,
        token,
    )
    .await?;
    if !verified_file(&metadata, drive, parent, item, name) {
        return Err(AccessOverviewError::Changed);
    }
    let mut url = format!("{base}/versions");
    let mut seen_pages = HashSet::new();
    let mut seen_ids = HashSet::new();
    let mut history = LibraryVersionHistory {
        versions: Vec::new(),
        truncated: false,
    };
    for page_index in 0..MAX_PAGES {
        if !seen_pages.insert(url.clone()) {
            return Err(AccessOverviewError::InvalidResponse);
        }
        let page = get_json(&client, session, key, cancelled, deadline, &url, token).await?;
        let values = page
            .get("value")
            .and_then(Value::as_array)
            .ok_or(AccessOverviewError::InvalidResponse)?;
        for raw in values {
            if history.versions.len() == MAX_VERSIONS {
                history.truncated = true;
                break;
            }
            let id = raw
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| {
                    !id.trim().is_empty() && id.len() <= 1024 && !id.chars().any(char::is_control)
                })
                .ok_or(AccessOverviewError::InvalidResponse)?;
            if !seen_ids.insert(id.to_owned()) {
                return Err(AccessOverviewError::InvalidResponse);
            }
            history.versions.push(project(raw, id));
        }
        let next = match page.get("@odata.nextLink") {
            None | Some(Value::Null) => None,
            Some(Value::String(next))
                if same_versions_collection(drive, item, next) && !seen_pages.contains(next) =>
            {
                Some(next)
            }
            _ => return Err(AccessOverviewError::InvalidResponse),
        };
        let Some(next) = next else { break };
        if history.truncated
            || history.versions.len() == MAX_VERSIONS
            || page_index + 1 == MAX_PAGES
        {
            history.truncated = true;
            break;
        }
        url = next.clone();
    }
    // A version collection is an observation, not an atomic historical
    // snapshot. Recheck the exact ordinary item and original parent/name.
    let final_item = get_json(
        &client,
        session,
        key,
        cancelled,
        deadline,
        &metadata_url,
        token,
    )
    .await?;
    if !verified_file(&final_item, drive, parent, item, name) {
        return Err(AccessOverviewError::Changed);
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    async fn fixture(responses: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let n = stream.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buffer[..n]);
                    if bytes.windows(4).any(|p| p == b"\r\n\r\n") {
                        break;
                    }
                }
                requests.push(String::from_utf8(bytes).unwrap());
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(150), listener.accept())
                    .await
                    .is_err()
            );
            requests
        });
        (
            format!("http://{addr}/v1.0/drives/b!drive/items/file"),
            task,
        )
    }

    fn response(status: &str, headers: &str, body: &Value) -> String {
        let body = body.to_string();
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }
    fn file() -> Value {
        json!({"id":"file","name":"Report.docx","file":{},"parentReference":{"driveId":"b!drive","id":"parent"}})
    }
    async fn execute(base: &str) -> Result<LibraryVersionHistory> {
        let session = Session::with_transport(
            crate::test_tab::ScriptedTab::answering(vec![]),
            crate::SessionConfig::default(),
        )
        .await
        .unwrap();
        read_from(
            strict_content::client().unwrap(),
            &session,
            session.cache_key(),
            "b!drive",
            "parent",
            "file",
            "Report.docx",
            &AtomicBool::new(false),
            "synthetic-token",
            crate::strict_permissions::deadline(),
            base,
        )
        .await
    }

    #[test]
    fn version_history_projection_redacts_opaque_ids_urls_author_and_unknown_metadata() {
        let raw = json!({"id":"2.0","lastModifiedBy":{"user":{"displayName":"Alex\u{200d} Demo","id":"secret-user"}},"size":42,"lastModifiedDateTime":"2026-01-02T03:04:05Z","@microsoft.graph.downloadUrl":"https://fake.invalid/secret","content":"secret-data"});
        let good = project(&raw, "2.0");
        assert_eq!(good.label.as_deref(), Some("2.0"));
        assert_eq!(good.modified_by.as_deref(), Some("Alex\u{200d} Demo"));
        assert_eq!(good.size, Some(42));
        assert_eq!(good.modified_at.as_deref(), Some("2026-01-02T03:04:05Z"));
        assert!(!format!("{good:?}").contains("Alex"));
        assert!(!format!("{good:?}").contains("secret"));
        let bad = project(
            &json!({"lastModifiedBy":{"user":{"displayName":"https\u{200c}://fake.invalid/secret"}},"lastModifiedDateTime":"https://fake.invalid","size":u64::MAX}),
            "https://fake.invalid/secret-id",
        );
        assert_eq!(bad.label, None);
        assert_eq!(bad.modified_at, None);
        assert_eq!(bad.modified_by, None);
        assert_eq!(bad.size, None);
    }

    #[test]
    fn version_history_next_link_is_exact_collection_only() {
        let base = format!("{GRAPH}/v1.0/drives/b%21drive/items/file/versions");
        assert!(same_versions_collection(
            "b!drive",
            "file",
            &format!("{base}?%24skiptoken=opaque%2bvalue&$top=30")
        ));
        for link in [
            format!("{base}?$skiptoken=%0a"),
            format!("{base}?$skiptoken=x&$skiptoken=y"),
            format!("{base}?$skiptoken=x&$orderby=id"),
            format!("{base}?$skiptoken=x&$top=501"),
            format!("{base}?$skiptoken=x&$expand=content"),
            format!("{GRAPH}/v1.0/drives/b!drive/items/other/versions?$skiptoken=x"),
            format!("{GRAPH}/v1.0/drives/b!drive/items/file/permissions?$skiptoken=x"),
            "https://fake.invalid/v1.0/drives/b!drive/items/file/versions?$skiptoken=x".into(),
        ] {
            assert!(
                !same_versions_collection("b!drive", "file", &link),
                "{link}"
            );
        }
    }

    #[tokio::test]
    async fn version_history_native_exact_metadata_no_raw_url_or_content() {
        let (base,requests)=fixture(vec![
            response("200 OK","",&file()),
            response("200 OK","",&json!({"value":[{"id":"2.0","lastModifiedBy":{"user":{"displayName":"Demo Author"}},"size":3,"@microsoft.graph.downloadUrl":"https://fake.invalid/secret"},{"id":"opaque-secret-id"}]})),
            response("200 OK","",&file()),
        ]).await;
        let result = execute(&base).await.unwrap();
        assert_eq!(result.versions.len(), 2);
        assert_eq!(result.versions[0].label.as_deref(), Some("2.0"));
        assert_eq!(result.versions[1].label, None);
        assert!(!result.truncated);
        assert!(!format!("{result:?}").contains("secret"));
        let requests = requests.await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].starts_with(&format!(
            "GET /v1.0/drives/b!drive/items/file?$select={ITEM_SELECT} "
        )));
        assert!(requests[1].starts_with("GET /v1.0/drives/b!drive/items/file/versions "));
        assert!(requests[2].starts_with(&format!(
            "GET /v1.0/drives/b!drive/items/file?$select={ITEM_SELECT} "
        )));
        for request in requests {
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer synthetic-token")
            );
            assert!(!request.to_ascii_lowercase().contains("referer:"));
        }
    }

    #[tokio::test]
    async fn version_history_rejects_redirect_foreign_duplicate_or_changed_parent() {
        for (page, expected) in [
            (
                response(
                    "302 Found",
                    "Location: https://fake.invalid/signed\r\n",
                    &json!({}),
                ),
                AccessOverviewError::Unavailable,
            ),
            (
                response(
                    "200 OK",
                    "",
                    &json!({"value":[{"id":"1.0"}],"@odata.nextLink":"https://fake.invalid/secret"}),
                ),
                AccessOverviewError::InvalidResponse,
            ),
            (
                response("200 OK", "", &json!({"value":[{"id":"1.0"},{"id":"1.0"}]})),
                AccessOverviewError::InvalidResponse,
            ),
        ] {
            let (base, requests) = fixture(vec![response("200 OK", "", &file()), page]).await;
            assert_eq!(execute(&base).await, Err(expected));
            assert_eq!(requests.await.unwrap().len(), 2);
        }
        let mut changed = file();
        changed["parentReference"]["id"] = json!("other");
        let (base, requests) = fixture(vec![
            response("200 OK", "", &file()),
            response("200 OK", "", &json!({"value":[{"id":"1.0"}]})),
            response("200 OK", "", &changed),
        ])
        .await;
        assert_eq!(execute(&base).await, Err(AccessOverviewError::Changed));
        assert_eq!(requests.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn version_history_cap_is_explicit_and_final_identity_checked() {
        let values = (0..=MAX_VERSIONS)
            .map(|id| json!({"id":format!("{id}.0")}))
            .collect::<Vec<_>>();
        let (base, requests) = fixture(vec![
            response("200 OK", "", &file()),
            response("200 OK", "", &json!({"value":values})),
            response("200 OK", "", &file()),
        ])
        .await;
        let history = execute(&base).await.unwrap();
        assert_eq!(history.versions.len(), MAX_VERSIONS);
        assert!(history.truncated);
        assert_eq!(requests.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn version_history_refuses_stale_or_page_only_before_token_lookup() {
        let session = Session::with_transport(
            crate::test_tab::ScriptedTab::answering(vec![]),
            crate::SessionConfig {
                native_http: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let flag = AtomicBool::new(false);
        assert_eq!(
            session
                .read_library_version_history(
                    session.cache_key(),
                    "b!drive",
                    "parent",
                    "file",
                    "Report.docx",
                    &flag
                )
                .await,
            Err(VersionHistoryError::Unsupported)
        );
        let key = session.cache_key();
        session.end_token_cooldowns();
        assert_eq!(
            session
                .read_library_version_history(
                    key,
                    "b!drive",
                    "parent",
                    "file",
                    "Report.docx",
                    &flag
                )
                .await,
            Err(VersionHistoryError::Stopped)
        );
    }
}
