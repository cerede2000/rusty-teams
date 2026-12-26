//! Strict, native-only creation of a new small Office file.
//! A verified original channel folder, conflictBehavior=fail, one fragment,
//! no overwrite/rename/retry/fallback, and an independent fresh item GET.
//! Only the old preauthenticated same-site upload session form is accepted;
//! authentication-required/unknown modes fail closed. No UI invokes this yet.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, HeaderMap,
};
use serde_json::{Value, json};

use crate::strict_content::path_id;
use crate::trusted_url::{channel_library_web_url, same_channel_library_upload_url};

pub(crate) const CREATE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_DOCUMENT_BYTES: usize = 16 * 1024;
const MAX_JSON_BYTES: usize = 1024 * 1024;

/// Redacted errors. No signed URL, raw error, response body or credentials.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SmallLibraryCreateError {
    #[error("invalid small library file name or content")]
    InvalidInput,
    #[error("library folder changed or could not be verified")]
    Changed,
    #[error("a file with that name already exists")]
    Conflict,
    #[error("small library creation is not supported by this session")]
    Unsupported,
    #[error("small library creation is unavailable")]
    Unavailable,
    #[error("small library creation stopped before sending file content")]
    Stopped,
    #[error("library creation could not be confirmed; check the original folder")]
    Unconfirmed,
}

/// Only verified item identity, not a preauthenticated or inferred URL.
/// The caller refreshes the original library and uses its normal row actions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreatedSmallLibraryFile {
    pub item_id: String,
    pub name: String,
    pub size: u64,
}

pub(crate) struct SmallCreate<'a> {
    drive: &'a str,
    parent: &'a str,
    name: &'a str,
    bytes: &'a [u8],
}

impl<'a> SmallCreate<'a> {
    pub(crate) fn new(
        drive: &'a str,
        parent: &'a str,
        name: &'a str,
        bytes: &'a [u8],
    ) -> Result<Self, SmallLibraryCreateError> {
        if !path_id(drive)
            || !path_id(parent)
            || !valid_name(name)
            || bytes.len() > MAX_DOCUMENT_BYTES
            || !bytes.starts_with(b"PK\x03\x04")
        {
            return Err(SmallLibraryCreateError::InvalidInput);
        }
        Ok(Self {
            drive,
            parent,
            name,
            bytes,
        })
    }
}

/// Conservative ordinary Office filename, not a path or a temporary lock file.
/// The UI additionally pins the extension to the explicitly selected kind.
fn valid_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 255
        || name.encode_utf16().count() > 255
        || name.trim() != name
        || name.ends_with('.')
        || name.chars().any(|c| c.is_control() || matches!(c, '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') || matches!(c, '"' | '*' | ':' | '<' | '>' | '?' | '/' | '\\' | '|' | '#' | '%'))
        || name.to_ascii_lowercase().contains("_vti_")
    {
        return false;
    }
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty()
        || stem.trim() != stem
        || stem.starts_with('.')
        || stem.ends_with('.')
        || stem.starts_with("~$")
        || !["docx", "xlsx", "pptx"]
            .iter()
            .any(|expected| ext.eq_ignore_ascii_case(expected))
    {
        return false;
    }
    let device = stem
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !["COM", "LPT"].iter().any(|prefix| {
            device
                .strip_prefix(prefix)
                .is_some_and(|number| number.len() == 1 && number.as_bytes()[0].is_ascii_digit())
        })
}

/// Build the exact filename for a selected blank document kind. The input is
/// the base name visible beside a fixed extension, never a path. Reject an
/// already-entered Office extension instead of silently renaming the file.
pub fn small_library_office_name(stem: &str, extension: &str) -> Option<String> {
    if !matches!(extension, "docx" | "xlsx" | "pptx")
        || stem.len() > 250
        || stem.rsplit_once('.').is_some_and(|(_, ext)| {
            [
                "docx", "xlsx", "pptx", "docm", "xlsm", "pptm", "doc", "xls", "ppt",
            ]
            .iter()
            .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
    {
        return None;
    }
    let name = format!("{stem}.{extension}");
    valid_name(&name).then_some(name)
}

fn encode_name(name: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            write!(&mut encoded, "%{byte:02X}").expect("write to string");
        }
    }
    encoded
}

fn folder_url(base: &str, target: &SmallCreate<'_>) -> String {
    format!(
        "{base}/v1.0/drives/{}/items/{}",
        encode_name(target.drive),
        encode_name(target.parent)
    )
}

fn named_url(base: &str, target: &SmallCreate<'_>) -> String {
    format!("{}:/{}", folder_url(base, target), encode_name(target.name))
}

fn single_header(
    headers: &HeaderMap,
    key: reqwest::header::HeaderName,
) -> Result<Option<&str>, SmallLibraryCreateError> {
    let values = headers.get_all(key);
    let mut iter = values.iter();
    let value = iter
        .next()
        .map(|value| {
            value
                .to_str()
                .map_err(|_| SmallLibraryCreateError::Unavailable)
        })
        .transpose()?;
    if iter.next().is_some() {
        return Err(SmallLibraryCreateError::Unavailable);
    }
    Ok(value)
}

fn ensure_current(current: &impl Fn() -> bool) -> Result<(), SmallLibraryCreateError> {
    if current() {
        Ok(())
    } else {
        Err(SmallLibraryCreateError::Stopped)
    }
}

fn graph_request(request: reqwest::RequestBuilder, token: &str) -> reqwest::RequestBuilder {
    request
        .bearer_auth(token)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .header(CACHE_CONTROL, "no-store")
}

async fn json_body(
    mut response: reqwest::Response,
    current: &impl Fn() -> bool,
) -> Result<Value, SmallLibraryCreateError> {
    ensure_current(current)?;
    if response.headers().contains_key(CONTENT_RANGE)
        || single_header(response.headers(), CONTENT_ENCODING)?
            .is_some_and(|value| !value.eq_ignore_ascii_case("identity"))
    {
        return Err(SmallLibraryCreateError::Unavailable);
    }
    let declared = match single_header(response.headers(), CONTENT_LENGTH)? {
        None => None,
        Some(length) => {
            if length.is_empty() || !length.bytes().all(|b| b.is_ascii_digit()) {
                return Err(SmallLibraryCreateError::Unavailable);
            }
            let length = length
                .parse::<usize>()
                .map_err(|_| SmallLibraryCreateError::Unavailable)?;
            if length > MAX_JSON_BYTES {
                return Err(SmallLibraryCreateError::Unavailable);
            }
            Some(length)
        }
    };
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| SmallLibraryCreateError::Unavailable)?
    {
        ensure_current(current)?;
        if chunk.len() > MAX_JSON_BYTES.saturating_sub(data.len()) {
            return Err(SmallLibraryCreateError::Unavailable);
        }
        data.extend_from_slice(&chunk);
    }
    if declared.is_some_and(|length| length != data.len()) {
        return Err(SmallLibraryCreateError::Unavailable);
    }
    ensure_current(current)?;
    serde_json::from_slice(&data).map_err(|_| SmallLibraryCreateError::Unavailable)
}

fn ordinary_folder_web_url(
    raw: &Value,
    target: &SmallCreate<'_>,
) -> Result<String, SmallLibraryCreateError> {
    if raw.get("id").and_then(Value::as_str) != Some(target.parent)
        || !raw.get("folder").is_some_and(Value::is_object)
        || ["file", "package", "remoteItem", "deleted"]
            .into_iter()
            .any(|key| raw.get(key).is_some_and(|value| !value.is_null()))
    {
        return Err(SmallLibraryCreateError::Changed);
    }
    // Root metadata may omit parentReference, but is still addressed by the
    // exact Graph drive/item route. Non-root folders must declare their drive.
    if raw
        .get("parentReference")
        .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return Err(SmallLibraryCreateError::Changed);
    }
    match raw.pointer("/parentReference/driveId") {
        Some(Value::String(drive)) if drive == target.drive => {}
        None | Some(Value::Null) if raw.get("root").is_some_and(Value::is_object) => {}
        _ => return Err(SmallLibraryCreateError::Changed),
    }
    let web = raw
        .get("webUrl")
        .and_then(Value::as_str)
        .ok_or(SmallLibraryCreateError::Changed)?;
    let checked = channel_library_web_url(web).ok_or(SmallLibraryCreateError::Changed)?;
    if checked.query().is_some() {
        return Err(SmallLibraryCreateError::Changed);
    }
    Ok(web.to_owned())
}

async fn verify_folder(
    client: &reqwest::Client,
    base: &str,
    target: &SmallCreate<'_>,
    token: &str,
    current: &impl Fn() -> bool,
) -> Result<String, SmallLibraryCreateError> {
    ensure_current(current)?;
    let response = graph_request(client.get(folder_url(base, target)), token)
        .send()
        .await
        .map_err(|_| SmallLibraryCreateError::Unavailable)?;
    ensure_current(current)?;
    if response.status().as_u16() != 200 {
        return Err(SmallLibraryCreateError::Unavailable);
    }
    ordinary_folder_web_url(&json_body(response, current).await?, target)
}

fn exact_creation_id(
    raw: &Value,
    target: &SmallCreate<'_>,
    require_parent: bool,
) -> Result<String, SmallLibraryCreateError> {
    let invalid = || SmallLibraryCreateError::Unconfirmed;
    let id = raw
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| path_id(id) && *id != target.parent)
        .ok_or_else(invalid)?;
    if raw.get("name").and_then(Value::as_str) != Some(target.name)
        || raw.get("size").and_then(Value::as_u64) != Some(target.bytes.len() as u64)
        || !raw.get("file").is_some_and(Value::is_object)
        || ["folder", "package", "remoteItem", "root", "deleted"]
            .into_iter()
            .any(|key| raw.get(key).is_some_and(|value| !value.is_null()))
    {
        return Err(invalid());
    }
    if raw
        .get("parentReference")
        .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return Err(invalid());
    }
    // A documented 201 completion response can omit parentReference. When
    // present it must not contradict the target; the independent GET must
    // always supply both exact drive and parent.
    for (pointer, expected) in [
        ("/parentReference/driveId", target.drive),
        ("/parentReference/id", target.parent),
    ] {
        match raw.pointer(pointer) {
            Some(Value::String(value)) if value == expected => {}
            None | Some(Value::Null) if !require_parent => {}
            _ => return Err(invalid()),
        }
    }
    Ok(id.to_owned())
}

pub(crate) async fn run(
    client: &reqwest::Client,
    target: &SmallCreate<'_>,
    token: &str,
    current: impl Fn() -> bool,
    dispatched: &AtomicBool,
) -> Result<CreatedSmallLibraryFile, SmallLibraryCreateError> {
    run_from(
        client,
        crate::scope::GRAPH,
        target,
        token,
        current,
        dispatched,
        same_channel_library_upload_url,
    )
    .await
}

async fn run_from(
    client: &reqwest::Client,
    base: &str,
    target: &SmallCreate<'_>,
    token: &str,
    current: impl Fn() -> bool,
    dispatched: &AtomicBool,
    validate_upload_url: impl Fn(&str, &str, &str) -> Option<url::Url>,
) -> Result<CreatedSmallLibraryFile, SmallLibraryCreateError> {
    let parent_web = verify_folder(client, base, target, token, &current).await?;
    ensure_current(&current)?;
    let response = graph_request(client.get(named_url(base, target)), token)
        .send()
        .await
        .map_err(|_| SmallLibraryCreateError::Unavailable)?;
    ensure_current(&current)?;
    match response.status().as_u16() {
        404 => {}
        200 | 409 | 412 => return Err(SmallLibraryCreateError::Conflict),
        _ => return Err(SmallLibraryCreateError::Unavailable),
    }
    drop(response);
    ensure_current(&current)?;
    let response = graph_request(
        client.post(format!("{}:/createUploadSession", named_url(base, target))),
        token,
    )
    .header(CONTENT_TYPE, "application/json")
    .body(
        json!({"item": {"name": target.name, "@microsoft.graph.conflictBehavior": "fail"}})
            .to_string(),
    )
    .send()
    .await
    .map_err(|_| SmallLibraryCreateError::Unavailable)?;
    ensure_current(&current)?;
    match response.status().as_u16() {
        200 => {}
        409 | 412 => return Err(SmallLibraryCreateError::Conflict),
        _ => return Err(SmallLibraryCreateError::Unavailable),
    }
    let session = json_body(response, &current).await?;
    let upload_url = session
        .get("uploadUrl")
        .and_then(Value::as_str)
        .and_then(|url| validate_upload_url(&parent_web, url, target.drive))
        .ok_or(SmallLibraryCreateError::Unsupported)?;
    // No bytes have left to the upload endpoint yet; let an abandoned upload
    // session expire instead of sending any cleanup or other cloud write.
    ensure_current(&current)?;
    let checked_parent = verify_folder(client, base, target, token, &current).await?;
    if checked_parent != parent_web {
        return Err(SmallLibraryCreateError::Changed);
    }
    ensure_current(&current)?;

    // Once content dispatch is attempted, cancellation/loss/mismatch is
    // unconfirmed unless an exact creation and independent GET verify it.
    // The returned capability is anonymous, not a Graph bearer target.
    dispatched.store(true, Ordering::Release);
    let size = target.bytes.len();
    let response = client
        .put(upload_url)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .header(CACHE_CONTROL, "no-store")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, size.to_string())
        .header(CONTENT_RANGE, format!("bytes 0-{}/{size}", size - 1))
        .body(target.bytes.to_vec())
        .send()
        .await
        .map_err(|_| SmallLibraryCreateError::Unconfirmed)?;
    if !current() {
        return Err(SmallLibraryCreateError::Unconfirmed);
    }
    match response.status().as_u16() {
        201 => {}
        409 | 412 => return Err(SmallLibraryCreateError::Conflict),
        _ => return Err(SmallLibraryCreateError::Unconfirmed),
    }
    let created = json_body(response, &current)
        .await
        .map_err(|_| SmallLibraryCreateError::Unconfirmed)?;
    let id = exact_creation_id(&created, target, false)?;
    if !current() {
        return Err(SmallLibraryCreateError::Unconfirmed);
    }
    let response = graph_request(
        client.get(format!(
            "{base}/v1.0/drives/{}/items/{}",
            encode_name(target.drive),
            encode_name(&id)
        )),
        token,
    )
    .send()
    .await
    .map_err(|_| SmallLibraryCreateError::Unconfirmed)?;
    if !current() || response.status().as_u16() != 200 {
        return Err(SmallLibraryCreateError::Unconfirmed);
    }
    let verified = json_body(response, &current)
        .await
        .map_err(|_| SmallLibraryCreateError::Unconfirmed)?;
    if exact_creation_id(&verified, target, true)? != id || !current() {
        return Err(SmallLibraryCreateError::Unconfirmed);
    }
    Ok(CreatedSmallLibraryFile {
        item_id: id,
        name: target.name.to_owned(),
        size: size as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const DOC: &[u8] = b"PK\x03\x04synthetic blank package";
    const DRIVE: &str = "b!drive";
    const PARENT: &str = "parent";
    const NAME: &str = "Nouveau document.docx";
    const WEB: &str = "https://contoso.sharepoint.com/sites/demo/Shared%20Documents";

    fn folder() -> Value {
        json!({"id":PARENT,"folder":{}, "root":{}, "webUrl":WEB,
            "parentReference":{"driveId":DRIVE}})
    }

    fn result(with_parent: bool) -> Value {
        let mut item = json!({"id":"newitem","name":NAME,"size":DOC.len(),"file":{}});
        if with_parent {
            item["parentReference"] = json!({"driveId":DRIVE,"id":PARENT});
        }
        item
    }

    #[test]
    fn small_create_pins_selected_office_extension_without_renaming() {
        for (stem, extension, expected) in [
            ("Projet été", "docx", "Projet été.docx"),
            ("Budget.2027", "xlsx", "Budget.2027.xlsx"),
            ("Présentation", "pptx", "Présentation.pptx"),
        ] {
            assert_eq!(
                small_library_office_name(stem, extension).as_deref(),
                Some(expected)
            );
        }
        for stem in [
            "",
            " ",
            " padded",
            "padded ",
            "../escape",
            "path/part",
            "a\\b",
            "CON",
            "LPT1",
            "~$lock",
            ".hidden",
            "trailing.",
            "bad%name",
            "Report.docx",
            "Report.XLSX",
            "Report.docm",
            "Report.xls",
        ] {
            assert!(
                small_library_office_name(stem, "docx").is_none(),
                "{stem:?}"
            );
        }
        assert!(small_library_office_name("Report", "docm").is_none());
        assert!(small_library_office_name("Report", "DOCX").is_none());
        assert_eq!(
            small_library_office_name(&"a".repeat(250), "docx")
                .unwrap()
                .len(),
            255
        );
        assert!(small_library_office_name(&"a".repeat(251), "docx").is_none());
    }

    #[test]
    fn small_create_pins_valid_office_name_and_package_bounds() {
        for name in [
            "Nouveau document.docx",
            "Report.xlsx",
            "Présentation.pptx",
            "Report.final.DOCX",
        ] {
            assert!(SmallCreate::new(DRIVE, PARENT, name, DOC).is_ok(), "{name}");
        }
        for name in [
            "",
            ".docx",
            "../Report.docx",
            "Report.docx ",
            "Report..docx",
            "a#b.docx",
            "%2e.docx",
            "Report.docm",
            "CON.docx",
            "LPT1.xlsx",
            "~$lock.pptx",
            "Report\n.docx",
            "x_vti_y.docx",
            "Report:1.docx",
        ] {
            assert!(
                SmallCreate::new(DRIVE, PARENT, name, DOC).is_err(),
                "{name}"
            );
        }
        assert!(SmallCreate::new(DRIVE, PARENT, NAME, b"").is_err());
        assert!(
            SmallCreate::new(DRIVE, PARENT, NAME, &vec![b'x'; MAX_DOCUMENT_BYTES + 1]).is_err()
        );
        assert!(SmallCreate::new("../drive", PARENT, NAME, DOC).is_err());
        let target = SmallCreate::new(DRIVE, PARENT, NAME, DOC).unwrap();
        assert_eq!(
            named_url(crate::scope::GRAPH, &target),
            "https://graph.microsoft.com/v1.0/drives/b%21drive/items/parent:/Nouveau%20document.docx"
        );
    }

    #[test]
    fn small_create_projection_requires_exact_parent_and_new_file_identity() {
        let target = SmallCreate::new(DRIVE, PARENT, NAME, DOC).unwrap();
        assert!(ordinary_folder_web_url(&folder(), &target).is_ok());
        let mut other = folder();
        other["parentReference"]["driveId"] = json!("foreign");
        assert_eq!(
            ordinary_folder_web_url(&other, &target),
            Err(SmallLibraryCreateError::Changed)
        );
        let mut root = folder();
        root.as_object_mut().unwrap().remove("parentReference");
        assert!(ordinary_folder_web_url(&root, &target).is_ok());
        let mut ordinary = root.clone();
        ordinary.as_object_mut().unwrap().remove("root");
        assert_eq!(
            ordinary_folder_web_url(&ordinary, &target),
            Err(SmallLibraryCreateError::Changed)
        );
        assert_eq!(
            exact_creation_id(&result(false), &target, false).unwrap(),
            "newitem"
        );
        assert_eq!(
            exact_creation_id(&result(false), &target, true),
            Err(SmallLibraryCreateError::Unconfirmed)
        );
        assert_eq!(
            exact_creation_id(&result(true), &target, true).unwrap(),
            "newitem"
        );
        for (key, value) in [
            ("id", json!(PARENT)),
            ("name", json!("different.docx")),
            ("size", json!(DOC.len() + 1)),
            ("folder", json!({})),
            ("package", json!({})),
            ("remoteItem", json!({})),
            ("deleted", json!({})),
            ("file", Value::Null),
        ] {
            let mut item = result(true);
            item[key] = value;
            assert_eq!(
                exact_creation_id(&item, &target, true),
                Err(SmallLibraryCreateError::Unconfirmed)
            );
        }
    }

    async fn fixture(
        responses: Vec<(u16, Value)>,
        stop_after: Option<(usize, std::sync::Arc<AtomicBool>)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let actual_upload = format!("{base}/upload");
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (index, (status, mut value)) in responses.into_iter().enumerate() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(socket.read_u8().await.unwrap());
                    assert!(head.len() < 16384);
                }
                let head = String::from_utf8(head).unwrap();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                assert!(length <= 16 * 1024);
                let mut body = vec![0; length];
                socket.read_exact(&mut body).await.unwrap();
                requests.push(head + &String::from_utf8_lossy(&body));
                if value.get("uploadUrl").and_then(Value::as_str) == Some("fixture-upload") {
                    value["uploadUrl"] = json!(actual_upload);
                }
                let content = value.to_string();
                if let Some((stop_at, flag)) = &stop_after {
                    if *stop_at == index {
                        flag.store(true, Ordering::Release);
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{content}",
                    content.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                drop(socket);
            }
            // No replay or cleanup follows an uncertain/refused operation.
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
            requests
        });
        (base, task)
    }

    fn preflight() -> Vec<(u16, Value)> {
        vec![
            (200, folder()),
            (404, json!({})),
            (200, json!({"uploadUrl":"fixture-upload"})),
            (200, folder()),
        ]
    }

    async fn simulate(
        responses: Vec<(u16, Value)>,
        cancel_after: Option<usize>,
        trusted: bool,
    ) -> (
        Result<CreatedSmallLibraryFile, SmallLibraryCreateError>,
        bool,
        Vec<String>,
    ) {
        let stopped = std::sync::Arc::new(AtomicBool::new(false));
        let (base, task) = fixture(responses, cancel_after.map(|i| (i, stopped.clone()))).await;
        let client = crate::strict_content::client().unwrap();
        let target = SmallCreate::new(DRIVE, PARENT, NAME, DOC).unwrap();
        let dispatched = AtomicBool::new(false);
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_from(
                &client,
                &base,
                &target,
                "synthetic-token",
                || !stopped.load(Ordering::Acquire),
                &dispatched,
                // Only this loopback fixture substitutes the service URL. The
                // real same-site capability validator has separate exact tests.
                |web, url, drive| {
                    (trusted && web == WEB && drive == DRIVE && url == format!("{base}/upload"))
                        .then(|| url::Url::parse(url).unwrap())
                },
            ),
        )
        .await
        .unwrap();
        let requests = task.await.unwrap();
        (result, dispatched.load(Ordering::Acquire), requests)
    }

    #[tokio::test]
    async fn small_create_requires_single_final_put_and_independent_verified_get() {
        let mut responses = preflight();
        responses.extend([(201, result(false)), (200, result(true))]);
        let (result, dispatched, requests) = simulate(responses, None, true).await;
        let item = result.unwrap();
        assert_eq!(item.item_id, "newitem");
        assert_eq!(item.name, NAME);
        assert!(dispatched);
        assert_eq!(requests.len(), 6);
        assert!(requests[0].starts_with("GET /v1.0/drives/b%21drive/items/parent "));
        assert!(
            requests[1]
                .starts_with("GET /v1.0/drives/b%21drive/items/parent:/Nouveau%20document.docx ")
        );
        assert!(requests[2].starts_with("POST /v1.0/drives/b%21drive/items/parent:/Nouveau%20document.docx:/createUploadSession "));
        assert!(requests[2].contains(r#""@microsoft.graph.conflictBehavior":"fail""#));
        assert!(requests[3].starts_with("GET /v1.0/drives/b%21drive/items/parent "));
        assert!(requests[4].starts_with("PUT /upload "));
        let anonymous = requests[4].to_ascii_lowercase();
        assert!(
            !anonymous.contains("authorization:")
                && !anonymous.contains("cookie:")
                && !anonymous.contains("referer:")
        );
        assert!(anonymous.contains(&format!(
            "content-range: bytes 0-{}/{}",
            DOC.len() - 1,
            DOC.len()
        )));
        assert!(requests[4].ends_with(std::str::from_utf8(DOC).unwrap()));
        assert!(requests[5].starts_with("GET /v1.0/drives/b%21drive/items/newitem "));
    }

    #[tokio::test]
    async fn small_create_never_replays_conflict_or_uncertain_completion() {
        for (status, error) in [
            (409, SmallLibraryCreateError::Conflict),
            (412, SmallLibraryCreateError::Conflict),
            (200, SmallLibraryCreateError::Unconfirmed),
            (202, SmallLibraryCreateError::Unconfirmed),
            (503, SmallLibraryCreateError::Unconfirmed),
            (302, SmallLibraryCreateError::Unconfirmed),
        ] {
            let mut responses = preflight();
            responses.push((status, result(true)));
            let (got, dispatched, requests) = simulate(responses, None, true).await;
            assert_eq!(got, Err(error));
            assert!(dispatched);
            assert_eq!(requests.len(), 5);
        }
        let mut responses = preflight();
        let mut wrong = result(true);
        wrong["parentReference"]["id"] = json!("other");
        responses.extend([(201, result(false)), (200, wrong)]);
        let (got, dispatched, requests) = simulate(responses, None, true).await;
        assert_eq!(got, Err(SmallLibraryCreateError::Unconfirmed));
        assert!(dispatched);
        assert_eq!(requests.len(), 6);
    }

    #[tokio::test]
    async fn small_create_refuses_existing_name_unknown_url_and_cancelled_parent() {
        let (got, dispatched, requests) =
            simulate(vec![(200, folder()), (200, json!({}))], None, true).await;
        assert_eq!(got, Err(SmallLibraryCreateError::Conflict));
        assert!(!dispatched);
        assert_eq!(requests.len(), 2);

        let (got, dispatched, requests) = simulate(preflight()[..3].to_vec(), None, false).await;
        assert_eq!(got, Err(SmallLibraryCreateError::Unsupported));
        assert!(!dispatched);
        assert_eq!(requests.len(), 3);

        let mut changed = preflight();
        changed[3].1["webUrl"] = json!("https://contoso.sharepoint.com/sites/demo/other");
        let (got, dispatched, requests) = simulate(changed, None, true).await;
        assert_eq!(got, Err(SmallLibraryCreateError::Changed));
        assert!(!dispatched);
        assert_eq!(requests.len(), 4);

        let (got, dispatched, requests) = simulate(preflight(), Some(3), true).await;
        assert_eq!(got, Err(SmallLibraryCreateError::Stopped));
        assert!(!dispatched);
        assert_eq!(requests.len(), 4);

        let mut committed = preflight();
        committed.push((201, result(false)));
        let (got, dispatched, requests) = simulate(committed, Some(4), true).await;
        assert_eq!(got, Err(SmallLibraryCreateError::Unconfirmed));
        assert!(dispatched);
        assert_eq!(requests.len(), 5);
    }
}
