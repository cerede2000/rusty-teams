//! Strict validation and read-only native preflight for future folder creation.
//!
//! No UI or cloud write is invoked here. Before use, a separate
//! native core path must prove the original channel's filesFolder and all
//! visible ordinary folder crumbs (no linked-library alias), freeze that
//! exact anchor/session before consent, then reobserve every ancestor under
//! the one-shot write lane. Only a fixed Graph POST and independent GET can
//! produce the creation receipt. No caller-supplied request URL or headers.

use crate::{
    Session,
    scope::GRAPH,
    strict_content::{self, path_id},
    trusted_url::library_sharepoint_url,
};
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fmt,
    fmt::Write as _,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::time::{Instant, sleep, sleep_until};
use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_normalization::UnicodeNormalization;

const MAX_ANCESTORS: usize = 16;
const MAX_USED_IDS: usize = 500;
const MAX_ORIGINAL_CRUMBS: usize = 17;
const MAX_METADATA_BODY: usize = 1024 * 1024;
const MAX_METADATA_TOTAL: usize = 4 * MAX_METADATA_BODY;
const PREFLIGHT_LIMIT: Duration = Duration::from_secs(30);
const CANCEL_POLL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum StrictFolderCreateError {
    #[error("invalid folder creation request")]
    InvalidInput,
    #[error("original library folder changed or could not be verified")]
    Changed,
    #[error("a folder or file with the same name already exists")]
    Conflict,
    #[error("folder preflight authorization expired")]
    Unauthorized,
    #[error("folder preflight metadata or deadline limit reached")]
    Limit,
    #[error("folder preflight is unavailable for this account or transport")]
    Unsupported,
    #[error("folder creation denied")]
    Denied,
    #[error("folder creation unavailable")]
    Unavailable,
    #[error("folder creation stopped before dispatch")]
    Stopped,
    #[error("folder creation could not be confirmed; check the original folder")]
    Unconfirmed,
}
type Result<T> = std::result::Result<T, StrictFolderCreateError>;

fn valid_tag(tag: &str) -> bool {
    !tag.trim().is_empty()
        && tag.trim() != "*"
        && tag.len() <= 1024
        && !tag.chars().any(char::is_control)
}
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.encode_utf16().count() <= 255
        && name.trim() == name
        && !name.ends_with('.')
        && !matches!(name, "." | "..")
        && !name.chars().any(|c| {
            c.is_control()
                || get_general_category(c) == GeneralCategory::Format
                || matches!(c, '"' | '*' | ':' | '<' | '>' | '?' | '/' | '\\' | '|')
        })
}

// Keep this policy aligned with the bounded local upload planner. Reject
// compatibility aliases rather than silently altering the submitted name.
fn component_ok(name: &str) -> bool {
    if !safe_name(name) {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !(matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(*prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    }))
}

fn new_name(name: &str, selected_root: bool) -> bool {
    if !component_ok(name) {
        return false;
    }
    let normalized: String = name.nfkc().collect();
    if !component_ok(&normalized) {
        return false;
    }
    let key: String = normalized
        .chars()
        .flat_map(char::to_uppercase)
        .nfkc()
        .collect();
    if !component_ok(&key) {
        return false;
    }
    let stem = key.split('.').next().unwrap_or("").trim_end();
    !name.starts_with('.')
        && !key.starts_with('.')
        && !key.starts_with("~$")
        && !key.contains("_VTI_")
        && key != "DESKTOP.INI"
        && !matches!(stem, "COM0" | "LPT0")
        && !key.contains(['#', '%'])
        && !(selected_root && key == "FORMS")
        && !name.starts_with(['゛', 'ဧ'])
}

fn decode_web_segment(raw: &str) -> Option<String> {
    let source = raw.as_bytes();
    let mut decoded = Vec::with_capacity(source.len());
    let mut i = 0;
    while i < source.len() {
        if source[i] == b'%' {
            let pair = source.get(i + 1..i + 3)?;
            if !pair.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            decoded.push(u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?);
            i += 3;
        } else {
            decoded.push(source[i]);
            i += 1;
        }
    }
    let segment = String::from_utf8(decoded).ok()?;
    if segment.is_empty()
        || matches!(segment.as_str(), "." | "..")
        || segment
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | '%' | '?' | '#'))
    {
        return None;
    }
    Some(segment)
}

fn origin(web: &str) -> Result<String> {
    let url = library_sharepoint_url(web).ok_or(StrictFolderCreateError::Changed)?;
    let host = url.host_str().ok_or(StrictFolderCreateError::Changed)?;
    let tenant = host
        .strip_suffix(".sharepoint.com")
        .or_else(|| host.strip_suffix(".sharepoint.us"))
        .ok_or(StrictFolderCreateError::Changed)?;
    if tenant.ends_with("-my") || url.query().is_some() {
        return Err(StrictFolderCreateError::Changed);
    }
    // Reject parser-normalized paths and personal-space URLs even if an
    // unexpected service response uses the tenant business hostname.
    let relative = web
        .strip_prefix("https://")
        .ok_or(StrictFolderCreateError::Changed)?;
    let raw_path = relative.find('/').map(|i| &relative[i..]).unwrap_or("/");
    if raw_path != url.path() || raw_path.contains("//") {
        return Err(StrictFolderCreateError::Changed);
    }
    let path = raw_path.trim_start_matches('/').trim_end_matches('/');
    if !path.is_empty() {
        for (index, segment) in path.split('/').enumerate() {
            let segment = decode_web_segment(segment).ok_or(StrictFolderCreateError::Changed)?;
            if index == 0 && segment.eq_ignore_ascii_case("personal") {
                return Err(StrictFolderCreateError::Changed);
            }
        }
    }
    Ok(host.into())
}

/// Exact managed site route, only for the conservative upload endpoint
/// profile. The root-site and arbitrary managed paths are not guessed.
fn upload_site_path(web: &str) -> Option<String> {
    origin(web).ok()?;
    let parsed = library_sharepoint_url(web)?;
    let mut parts = parsed.path().trim_start_matches('/').split('/');
    let collection = parts.next()?;
    let name = parts.next()?;
    if !matches!(collection, "sites" | "teams") || decode_web_segment(name).is_none() {
        return None;
    }
    Some(format!("/{collection}/{name}"))
}

fn valid_origin_host(host: &str) -> bool {
    host.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        && origin(&format!("https://{host}/")).is_ok_and(|actual| actual == host)
}

/// The UI must capture these identities only from channel-root and admitted
/// direct-child navigation (not reconstructed from breadcrumbs after
/// navigation). The eventual native caller must bind them to its original
/// account, engine and epoch, in addition to the fresh Graph observations.
#[derive(Clone)]
pub struct OriginalFolderIdentity {
    drive: String,
    item: String,
    parent: String,
    name: String,
    e_tag: String,
}
impl OriginalFolderIdentity {
    pub fn new(drive: &str, item: &str, parent: &str, name: &str, e_tag: &str) -> Result<Self> {
        if ![drive, item, parent].into_iter().all(path_id)
            || item == parent
            || !safe_name(name)
            || !valid_tag(e_tag)
        {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        Ok(Self {
            drive: drive.into(),
            item: item.into(),
            parent: parent.into(),
            name: name.into(),
            e_tag: e_tag.into(),
        })
    }

    fn verify(&self, raw: &Value, origin_host: &str, initial: bool) -> Result<()> {
        exact_folder(
            raw,
            &self.drive,
            &self.item,
            &self.parent,
            &self.name,
            origin_host,
        )?;
        if initial && text(raw, "eTag")? != self.e_tag {
            return Err(StrictFolderCreateError::Changed);
        }
        Ok(())
    }
}

fn team_id_ok(team: &str) -> bool {
    team.len() == 36
        && team.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn channel_id_ok(channel: &str) -> bool {
    channel.len() <= 512
        && channel
            .strip_prefix("19:")
            .and_then(|id| id.strip_suffix("@thread.tacv2"))
            .is_some_and(|id| {
                !id.is_empty()
                    && id.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'!')
                    })
            })
}

/// Exact original channel-root to selected destination chain. Native code
/// must obtain the first observation from the fixed channel filesFolder
/// endpoint, then independently GET every item using its pinned ID, including
/// the channel root. A linked alias can never be made safe by fresh metadata
/// alone: the caller must additionally prove its original UI provenance.
#[derive(Clone)]
pub struct OriginalFolderRequest {
    team: String,
    channel: String,
    folders: Vec<OriginalFolderIdentity>,
    origin_host: String,
    upload_site: Option<String>,
    excluded: HashSet<String>,
}
impl OriginalFolderRequest {
    pub fn new(
        team: &str,
        channel: &str,
        expected: &[OriginalFolderIdentity],
        original_root_web_url: &str,
    ) -> Result<Self> {
        if !team_id_ok(team)
            || !channel_id_ok(channel)
            || expected.is_empty()
            || expected.len() > MAX_ORIGINAL_CRUMBS
        {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        let root = &expected[0];
        let origin_host = origin(original_root_web_url)?;
        if !valid_origin_host(&origin_host) {
            return Err(StrictFolderCreateError::Changed);
        }
        let mut excluded = HashSet::new();
        excluded.insert(root.parent.clone());
        let mut previous = root.parent.as_str();
        for folder in expected {
            if folder.drive != root.drive
                || folder.parent != previous
                || !excluded.insert(folder.item.clone())
            {
                return Err(StrictFolderCreateError::InvalidInput);
            }
            previous = &folder.item;
        }
        Ok(Self {
            team: team.into(),
            channel: channel.into(),
            folders: expected.to_vec(),
            origin_host,
            upload_site: upload_site_path(original_root_web_url),
            excluded,
        })
    }

    fn channel_path(&self) -> String {
        format!(
            "/v1.0/teams/{}/channels/{}/filesFolder",
            encode(&self.team),
            encode(&self.channel)
        )
    }

    fn fixed_paths(&self) -> Vec<String> {
        self.folders
            .iter()
            .map(|folder| {
                format!(
                    "/v1.0/drives/{}/items/{}",
                    encode(&folder.drive),
                    encode(&folder.item)
                )
            })
            .collect()
    }

    fn verify(&self, channel_root: &Value, fixed: &[Value], initial: bool) -> Result<()> {
        if fixed.len() != self.folders.len() {
            return Err(StrictFolderCreateError::Changed);
        }
        self.folders[0].verify(channel_root, &self.origin_host, initial)?;
        for (folder, raw) in self.folders.iter().zip(fixed) {
            folder.verify(raw, &self.origin_host, initial)?;
        }
        Ok(())
    }
}

/// A distinct proof type is only obtained after matching the fresh channel
/// endpoint response and every independent fixed GET. The native caller is
/// responsible for making those reads from the original account.
#[derive(Clone)]
struct OriginalFolderChain {
    request: OriginalFolderRequest,
}
impl OriginalFolderChain {
    fn new(request: OriginalFolderRequest, channel_root: &Value, fixed: &[Value]) -> Result<Self> {
        request.verify(channel_root, fixed, true)?;
        Ok(Self { request })
    }
}

#[derive(Clone)]
pub struct FolderCreateAnchor {
    operation: Arc<()>,
    claimed: Arc<AtomicBool>,
    queue: Option<crate::session::FolderQueueIdentity>,
    key: (u64, u64),
    drive: String,
    item: String,
    origin_host: String,
    original: OriginalFolderChain,
}
impl FolderCreateAnchor {
    /// Private until native preflight proves the original channel path and
    /// exact session. The chain is constructed only from matched observations.
    fn new(
        key: (u64, u64),
        original: OriginalFolderChain,
        queue: Option<crate::session::FolderQueueIdentity>,
    ) -> Self {
        let target = original
            .request
            .folders
            .last()
            .expect("verified nonempty chain");
        Self {
            operation: Arc::new(()),
            claimed: Arc::new(AtomicBool::new(false)),
            queue,
            key,
            drive: target.drive.clone(),
            item: target.item.clone(),
            origin_host: original.request.origin_host.clone(),
            original,
        }
    }
}

pub(crate) fn preflight_deadline() -> Instant {
    Instant::now() + PREFLIGHT_LIMIT
}

fn check(
    session: &Session,
    key: (u64, u64),
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<()> {
    if !strict_content::current(session, key, cancelled) {
        return Err(StrictFolderCreateError::Stopped);
    }
    if Instant::now() >= deadline {
        return Err(StrictFolderCreateError::Limit);
    }
    Ok(())
}

async fn stopped(session: &Session, key: (u64, u64), cancelled: &AtomicBool) {
    while strict_content::current(session, key, cancelled) {
        sleep(CANCEL_POLL).await;
    }
}

/// Race the original epoch/cancel flag and the absolute deadline against
/// both token lookup and the complete read. No request is retried.
pub(crate) async fn bounded<T>(
    session: &Session,
    key: (u64, u64),
    cancelled: &AtomicBool,
    deadline: Instant,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    check(session, key, cancelled, deadline)?;
    let result = tokio::select! {
        biased;
        _ = stopped(session, key, cancelled) => Err(StrictFolderCreateError::Stopped),
        _ = sleep_until(deadline) => Err(StrictFolderCreateError::Limit),
        result = work => result,
    };
    check(session, key, cancelled, deadline)?;
    result
}

async fn get_original_json(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    session: &Session,
    key: (u64, u64),
    cancelled: &AtomicBool,
    deadline: Instant,
    remaining: &mut usize,
) -> Result<Value> {
    check(session, key, cancelled, deadline)?;
    let response = client
        .get(url)
        .bearer_auth(token)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .header(CACHE_CONTROL, "no-store")
        .send()
        .await
        .map_err(|_| StrictFolderCreateError::Unavailable)?;
    check(session, key, cancelled, deadline)?;
    match response.status().as_u16() {
        200 => {}
        401 => return Err(StrictFolderCreateError::Unauthorized),
        403 => return Err(StrictFolderCreateError::Denied),
        404 => return Err(StrictFolderCreateError::Changed),
        _ => return Err(StrictFolderCreateError::Unavailable),
    }
    read_metadata_json(response, session, key, cancelled, deadline, remaining).await
}

async fn read_metadata_json(
    mut response: reqwest::Response,
    session: &Session,
    key: (u64, u64),
    cancelled: &AtomicBool,
    deadline: Instant,
    remaining: &mut usize,
) -> Result<Value> {
    let headers = response.headers();
    let encodings = headers.get_all(CONTENT_ENCODING);
    let mut encodings = encodings.iter();
    if encodings.next().is_some_and(|value| {
        value
            .to_str()
            .ok()
            .is_none_or(|value| !value.eq_ignore_ascii_case("identity"))
    }) || encodings.next().is_some()
        || headers.contains_key(CONTENT_RANGE)
    {
        return Err(StrictFolderCreateError::Unavailable);
    }
    let lengths = headers.get_all(CONTENT_LENGTH);
    let mut lengths = lengths.iter();
    let length = if let Some(value) = lengths.next() {
        let digits = value
            .to_str()
            .ok()
            .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
            .ok_or(StrictFolderCreateError::Unavailable)?;
        if lengths.next().is_some() {
            return Err(StrictFolderCreateError::Unavailable);
        }
        let length = digits
            .parse::<usize>()
            .map_err(|_| StrictFolderCreateError::Limit)?;
        if length > MAX_METADATA_BODY || length > *remaining {
            return Err(StrictFolderCreateError::Limit);
        }
        Some(length)
    } else {
        None
    };
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| StrictFolderCreateError::Unavailable)?
    {
        check(session, key, cancelled, deadline)?;
        if chunk.len() > MAX_METADATA_BODY.saturating_sub(bytes.len()) || chunk.len() > *remaining {
            return Err(StrictFolderCreateError::Limit);
        }
        if length.is_some_and(|length| chunk.len() > length.saturating_sub(bytes.len())) {
            return Err(StrictFolderCreateError::Unavailable);
        }
        *remaining -= chunk.len();
        bytes.extend_from_slice(&chunk);
    }
    check(session, key, cancelled, deadline)?;
    if length.is_some_and(|length| length != bytes.len()) {
        return Err(StrictFolderCreateError::Unavailable);
    }
    serde_json::from_slice(&bytes).map_err(|_| StrictFolderCreateError::Unavailable)
}

/// The external production entry point cannot supply a URL or HTTP client.
/// The private loopback seam is exercised only by synthetic tests.
pub(crate) async fn read_original_chain(
    session: &Session,
    key: (u64, u64),
    request: OriginalFolderRequest,
    cancelled: &AtomicBool,
    token: &str,
    deadline: Instant,
) -> Result<FolderCreateAnchor> {
    let client = strict_content::client().ok_or(StrictFolderCreateError::Unavailable)?;
    read_original_chain_from(
        &client, session, key, request, cancelled, token, deadline, GRAPH,
    )
    .await
}

async fn read_original_chain_from(
    client: &reqwest::Client,
    session: &Session,
    key: (u64, u64),
    request: OriginalFolderRequest,
    cancelled: &AtomicBool,
    token: &str,
    deadline: Instant,
    base: &str,
) -> Result<FolderCreateAnchor> {
    bounded(session, key, cancelled, deadline, async {
        let mut remaining = MAX_METADATA_TOTAL;
        let root = get_original_json(
            client,
            &format!("{base}{}", request.channel_path()),
            token,
            session,
            key,
            cancelled,
            deadline,
            &mut remaining,
        )
        .await?;
        // Never follow a wrong channel anchor with further ID requests.
        request.folders[0].verify(&root, &request.origin_host, true)?;
        let mut fixed = Vec::with_capacity(request.folders.len());
        for (expected, path) in request.folders.iter().zip(request.fixed_paths()) {
            let item = get_original_json(
                client,
                &format!("{base}{path}"),
                token,
                session,
                key,
                cancelled,
                deadline,
                &mut remaining,
            )
            .await?;
            expected.verify(&item, &request.origin_host, true)?;
            fixed.push(item);
        }
        let proof = OriginalFolderChain::new(request, &root, &fixed)?;
        check(session, key, cancelled, deadline)?;
        Ok(FolderCreateAnchor::new(
            key,
            proof,
            Some(session.original_folder_queue_identity()),
        ))
    })
    .await
}

/// A verified receipt is only constructed by the module's response projector.
/// The eventual native transport will call it solely for an actual 201 and
/// an independent fixed Graph GET. Creation eTag is an observation: it can
/// legitimately change when our own children are subsequently added.
#[derive(Clone)]
pub struct StrictCreatedFolder {
    operation: Arc<()>,
    key: (u64, u64),
    drive: String,
    item: String,
    parent: String,
    name: String,
    e_tag: String,
    origin_host: String,
}
impl StrictCreatedFolder {
    pub fn item_id(&self) -> &str {
        &self.item
    }
    pub fn parent_id(&self) -> &str {
        &self.parent
    }
    pub fn drive_id(&self) -> &str {
        &self.drive
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn creation_e_tag(&self) -> &str {
        &self.e_tag
    }
}

impl fmt::Debug for StrictCreatedFolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StrictCreatedFolder(<redacted identity>)")
    }
}

pub struct StrictFolderCreateTarget {
    anchor: FolderCreateAnchor,
    ancestors: Vec<StrictCreatedFolder>,
    used: HashSet<String>,
    name: String,
}
impl fmt::Debug for StrictFolderCreateTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StrictFolderCreateTarget")
            .field("ancestor_count", &self.ancestors.len())
            .finish()
    }
}
impl StrictFolderCreateTarget {
    fn new(
        anchor: &FolderCreateAnchor,
        ancestors: &[StrictCreatedFolder],
        used_ids: &[String],
        name: &str,
    ) -> Result<Self> {
        if ancestors.len() >= MAX_ANCESTORS
            || used_ids.len() >= MAX_USED_IDS
            || !new_name(name, ancestors.is_empty())
        {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        let mut used = HashSet::new();
        for id in used_ids {
            if !path_id(id)
                || anchor.original.request.excluded.contains(id)
                || !used.insert(id.clone())
            {
                return Err(StrictFolderCreateError::InvalidInput);
            }
        }
        let mut previous = anchor.item.as_str();
        let mut chain_ids = HashSet::new();
        for (depth, folder) in ancestors.iter().enumerate() {
            if !Arc::ptr_eq(&folder.operation, &anchor.operation)
                || folder.key != anchor.key
                || folder.drive != anchor.drive
                || folder.origin_host != anchor.origin_host
                || folder.parent != previous
                || !used.contains(&folder.item)
                || !chain_ids.insert(folder.item.as_str())
                || !new_name(&folder.name, depth == 0)
                || !valid_tag(&folder.e_tag)
            {
                return Err(StrictFolderCreateError::InvalidInput);
            }
            previous = &folder.item;
        }
        used.extend(anchor.original.request.excluded.iter().cloned());
        Ok(Self {
            anchor: anchor.clone(),
            ancestors: ancestors.to_vec(),
            used,
            name: name.into(),
        })
    }

    pub fn expected_key(&self) -> (u64, u64) {
        self.anchor.key
    }
    fn current_parent(&self) -> &str {
        self.ancestors
            .last()
            .map(|folder| folder.item.as_str())
            .unwrap_or(self.anchor.item.as_str())
    }
    fn create_path(&self) -> String {
        format!(
            "/v1.0/drives/{}/items/{}/children?@microsoft.graph.conflictBehavior=fail",
            encode(&self.anchor.drive),
            encode(self.current_parent())
        )
    }
    fn named_path(&self) -> String {
        format!(
            "/v1.0/drives/{}/items/{}:/{}",
            encode(&self.anchor.drive),
            encode(self.current_parent()),
            encode(&self.name)
        )
    }
    fn body(&self) -> Value {
        json!({"name":self.name,"folder":{},"@microsoft.graph.conflictBehavior":"fail"})
    }
}

fn encode(name: &str) -> String {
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

fn ordinary_folder(raw: &Value) -> bool {
    raw.get("folder").is_some_and(Value::is_object)
        && ["file", "package", "remoteItem", "root", "deleted"]
            .into_iter()
            .all(|field| raw.get(field).is_none_or(Value::is_null))
}
fn text<'a>(raw: &'a Value, field: &str) -> Result<&'a str> {
    raw.get(field)
        .and_then(Value::as_str)
        .ok_or(StrictFolderCreateError::Changed)
}

fn exact_folder(
    raw: &Value,
    drive: &str,
    item: &str,
    parent: &str,
    name: &str,
    origin_host: &str,
) -> Result<()> {
    if !ordinary_folder(raw)
        || text(raw, "id")? != item
        || text(raw, "name")? != name
        || !valid_tag(text(raw, "eTag")?)
        || raw
            .pointer("/parentReference/driveId")
            .and_then(Value::as_str)
            != Some(drive)
        || raw.pointer("/parentReference/id").and_then(Value::as_str) != Some(parent)
        || origin(text(raw, "webUrl")?)? != origin_host
    {
        return Err(StrictFolderCreateError::Changed);
    }
    Ok(())
}

/// The native operation (not a caller-supplied ID count) must own this phase.
/// Once a write might have been sent, it must never replay it or return to
/// Initial. Later observations allow changed eTags since creation may have
/// changed parent revisions. These checks are not an atomic server snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OriginalRevision {
    Initial,
    Later,
}
fn verify_ancestry(
    target: &StrictFolderCreateTarget,
    channel_root: &Value,
    original_fixed: &[Value],
    ancestors: &[Value],
    revision: OriginalRevision,
) -> Result<()> {
    let anchor = &target.anchor;
    anchor.original.request.verify(
        channel_root,
        original_fixed,
        matches!(revision, OriginalRevision::Initial),
    )?;
    if ancestors.len() != target.ancestors.len() {
        return Err(StrictFolderCreateError::Changed);
    }
    for (expected, raw) in target.ancestors.iter().zip(ancestors) {
        exact_folder(
            raw,
            &anchor.drive,
            &expected.item,
            &expected.parent,
            &expected.name,
            &anchor.origin_host,
        )?;
    }
    Ok(())
}

fn admit_absent_name(status: u16) -> Result<()> {
    match status {
        404 => Ok(()),
        200 | 409 | 412 => Err(StrictFolderCreateError::Conflict),
        403 => Err(StrictFolderCreateError::Denied),
        _ => Err(StrictFolderCreateError::Unavailable),
    }
}
fn post_status(status: u16, raw: Option<&Value>) -> Result<()> {
    if status == 201 {
        return Ok(());
    }
    if status == 409
        && raw
            .and_then(|body| body.pointer("/error/code"))
            .and_then(Value::as_str)
            .is_some_and(|code| {
                code.eq_ignore_ascii_case("nameAlreadyExists")
                    || code.eq_ignore_ascii_case("itemAlreadyExists")
            })
    {
        return Err(StrictFolderCreateError::Conflict);
    }
    Err(StrictFolderCreateError::Unconfirmed)
}

/// Validate a documented exact 201 body and the independent exact GET. The
/// actual native transport must also reobserve the original ancestry after
/// the POST before exposing this receipt. Missing/mismatched identity is
/// unconfirmed; never delete, replay or adopt an existing item.
fn admit_creation_response<'a>(
    target: &StrictFolderCreateTarget,
    post: &'a Value,
) -> Result<(&'a str, &'a str)> {
    let invalid = || StrictFolderCreateError::Unconfirmed;
    let item = post
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| path_id(id) && !target.used.contains(*id))
        .ok_or_else(invalid)?;
    let tag = post
        .get("eTag")
        .and_then(Value::as_str)
        .filter(|tag| valid_tag(tag))
        .ok_or_else(invalid)?;
    if !ordinary_folder(post)
        || post.get("name").and_then(Value::as_str) != Some(&target.name)
        || post
            .get("size")
            .is_some_and(|size| size.as_u64() != Some(0))
        || post
            .pointer("/folder/childCount")
            .is_some_and(|count| count.as_u64() != Some(0))
    {
        return Err(invalid());
    }
    if post
        .get("parentReference")
        .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return Err(invalid());
    }
    for (pointer, expected) in [
        ("/parentReference/driveId", target.anchor.drive.as_str()),
        ("/parentReference/id", target.current_parent()),
    ] {
        match post.pointer(pointer) {
            Some(Value::String(value)) if value == expected => {}
            None | Some(Value::Null) => {}
            _ => return Err(invalid()),
        }
    }
    if post.get("webUrl").is_some_and(|value| {
        !value.is_null()
            && !value
                .as_str()
                .is_some_and(|web| origin(web).is_ok_and(|host| host == target.anchor.origin_host))
    }) {
        return Err(invalid());
    }
    Ok((item, tag))
}

fn verify_creation(
    target: &StrictFolderCreateTarget,
    post: &Value,
    fresh: &Value,
) -> Result<StrictCreatedFolder> {
    let invalid = || StrictFolderCreateError::Unconfirmed;
    let (item, tag) = admit_creation_response(target, post)?;
    exact_folder(
        fresh,
        &target.anchor.drive,
        item,
        target.current_parent(),
        &target.name,
        &target.anchor.origin_host,
    )
    .map_err(|_| invalid())?;
    if fresh.get("eTag").and_then(Value::as_str) != Some(tag)
        || fresh.pointer("/folder/childCount").and_then(Value::as_u64) != Some(0)
        || fresh
            .get("size")
            .is_some_and(|size| size.as_u64() != Some(0))
    {
        return Err(invalid());
    }
    Ok(StrictCreatedFolder {
        operation: Arc::clone(&target.anchor.operation),
        key: target.anchor.key,
        drive: target.anchor.drive.clone(),
        item: item.into(),
        parent: target.current_parent().into(),
        name: target.name.clone(),
        e_tag: tag.into(),
        origin_host: target.anchor.origin_host.clone(),
    })
}

/// Private create-only file protocol for the future mixed import. It is
/// deliberately not a production caller and does not change new_bound's
/// mixed-plan refusal. The selected root must already have been verified.
struct StrictFileCreateTarget {
    parent: StrictFolderCreateTarget,
    site: String,
    size: u64,
}

impl StrictFileCreateTarget {
    fn new(
        anchor: &FolderCreateAnchor,
        ancestors: &[StrictCreatedFolder],
        used_ids: &[String],
        name: &str,
        size: u64,
    ) -> Result<Self> {
        if ancestors.is_empty() || size == 0 || size > MAX_PLANNED_FILE_BYTES {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        let site = anchor
            .original
            .request
            .upload_site
            .clone()
            .ok_or(StrictFolderCreateError::Unsupported)?;
        Ok(Self {
            parent: StrictFolderCreateTarget::new(anchor, ancestors, used_ids, name)?,
            site,
            size,
        })
    }

    fn session_path(&self) -> String {
        format!(
            "/v1.0/drives/{}/items/{}:/{}:/createUploadSession?@microsoft.graph.conflictBehavior=fail",
            encode(&self.parent.anchor.drive),
            encode(self.parent.current_parent()),
            encode(&self.parent.name),
        )
    }

    fn session_body(&self) -> Value {
        json!({"item": {"name": self.parent.name, "@microsoft.graph.conflictBehavior": "fail"}, "deferCommit": false})
    }

    fn content_range(&self) -> String {
        format!("bytes 0-{}/{}", self.size - 1, self.size)
    }

    fn verify_ancestry(
        &self,
        channel: &Value,
        original: &[Value],
        ancestors: &[Value],
    ) -> Result<()> {
        verify_ancestry(
            &self.parent,
            channel,
            original,
            ancestors,
            OriginalRevision::Later,
        )?;
        if std::iter::once(channel)
            .chain(original)
            .chain(ancestors)
            .any(|raw| {
                raw.get("webUrl")
                    .and_then(Value::as_str)
                    .and_then(upload_site_path)
                    .as_deref()
                    != Some(&self.site)
            })
        {
            return Err(StrictFolderCreateError::Changed);
        }
        Ok(())
    }
}

/// The upload session URL is a sensitive bearer-equivalent capability.
/// Accept only the exact opaque HTTPS URL on the verified library origin,
/// and a conservative SharePoint upload endpoint shape. Actual tenant
/// endpoint compatibility must be proved separately before activation.
/// No Debug, logging, export, redirect, token forwarding, or later reuse.
struct StrictSignedUploadUrl(url::Url);

fn valid_opaque_component(value: &str, path: bool) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let Some(pair) = bytes.get(i + 1..i + 3) else {
                return false;
            };
            if !pair.iter().all(u8::is_ascii_hexdigit) {
                return false;
            }
            let Some(decoded) = std::str::from_utf8(pair)
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            else {
                return false;
            };
            if decoded.is_ascii_control()
                || (path && matches!(decoded, b'/' | b'\\' | b'%' | b'?' | b'#'))
            {
                return false;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    true
}

impl StrictSignedUploadUrl {
    fn from_session(target: &StrictFileCreateTarget, raw: &Value) -> Result<Self> {
        let invalid = || StrictFolderCreateError::Unconfirmed;
        let signed = raw
            .get("uploadUrl")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let url = library_sharepoint_url(signed).ok_or_else(invalid)?;
        if url.host_str() != Some(&target.parent.anchor.origin_host)
            || url.as_str() != signed
            || !url
                .query()
                .is_some_and(|query| !query.is_empty() && valid_opaque_component(query, false))
            || !valid_opaque_component(url.path(), true)
            || url.path().contains("//")
        {
            return Err(invalid());
        }
        let Some((site, api)) = url.path().split_once("/_api/v2.0/") else {
            return Err(invalid());
        };
        let parts: Vec<_> = api.split('/').collect();
        if site != target.site
            || parts.len() != 5
            || parts[0] != "drives"
            || parts[2] != "items"
            || parts[4] != "uploadSession"
            || decode_web_segment(parts[1]).as_deref() != Some(&target.parent.anchor.drive)
            || decode_web_segment(parts[3]).as_deref() != Some(target.parent.current_parent())
        {
            return Err(invalid());
        }
        // Stronger than the unproven service contract: require exactly one
        // literal overwrite=false, and refuse alternate/duplicate explicit
        // conflict flags or query separator ambiguity. Never rewrite a
        // signed URL. Other signed values remain opaque.
        let query = url.query().ok_or_else(invalid)?;
        if query.contains(';')
            || query
                .split('&')
                .filter(|pair| *pair == "overwrite=false")
                .count()
                != 1
        {
            return Err(invalid());
        }
        let mut overwrite = false;
        let mut conflict = false;
        for (key, value) in url.query_pairs() {
            if key.is_empty()
                || !key.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'@')
                })
                || value.contains(['&', ';', '%'])
            {
                return Err(invalid());
            }
            if key.eq_ignore_ascii_case("overwrite") {
                if overwrite || key != "overwrite" || value != "false" {
                    return Err(invalid());
                }
                overwrite = true;
            } else if key.eq_ignore_ascii_case("@microsoft.graph.conflictBehavior")
                || key.eq_ignore_ascii_case("conflictBehavior")
            {
                if conflict || key != "@microsoft.graph.conflictBehavior" || value != "fail" {
                    return Err(invalid());
                }
                conflict = true;
            }
        }
        if !overwrite {
            return Err(invalid());
        }
        Ok(Self(url))
    }
}

struct StrictCreatedFile {
    item: String,
    e_tag: String,
    size: u64,
}

impl fmt::Debug for StrictCreatedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StrictCreatedFile(<redacted identity>)")
    }
}

fn ordinary_file(raw: &Value) -> bool {
    raw.get("file").is_some_and(Value::is_object)
        && ["folder", "package", "remoteItem", "root", "deleted"]
            .into_iter()
            .all(|field| raw.get(field).is_none_or(Value::is_null))
}

/// The final response is not enough on its own. Confirm exact identity,
/// concrete revision, file facet, name, size, parent, drive and origin on
/// independent GET. Do not equate metadata with a remote content hash.
fn verify_file_creation(
    target: &StrictFileCreateTarget,
    post: &Value,
    fresh: &Value,
) -> Result<StrictCreatedFile> {
    let invalid = || StrictFolderCreateError::Unconfirmed;
    let item = post
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| path_id(id) && !target.parent.used.contains(*id))
        .ok_or_else(invalid)?;
    let tag = post
        .get("eTag")
        .and_then(Value::as_str)
        .filter(|tag| valid_tag(tag))
        .ok_or_else(invalid)?;
    for raw in [post, fresh] {
        if !ordinary_file(raw)
            || raw.get("id").and_then(Value::as_str) != Some(item)
            || raw.get("eTag").and_then(Value::as_str) != Some(tag)
            || raw.get("name").and_then(Value::as_str) != Some(&target.parent.name)
            || raw.get("size").and_then(Value::as_u64) != Some(target.size)
            || raw
                .pointer("/parentReference/driveId")
                .and_then(Value::as_str)
                != Some(&target.parent.anchor.drive)
            || raw.pointer("/parentReference/id").and_then(Value::as_str)
                != Some(target.parent.current_parent())
            || raw
                .get("webUrl")
                .and_then(Value::as_str)
                .and_then(|web| origin(web).ok())
                .as_deref()
                != Some(&target.parent.anchor.origin_host)
            || raw
                .get("webUrl")
                .and_then(Value::as_str)
                .and_then(upload_site_path)
                .as_deref()
                != Some(&target.site)
        {
            return Err(invalid());
        }
    }
    Ok(StrictCreatedFile {
        item: item.into(),
        e_tag: tag.into(),
        size: target.size,
    })
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum FileCreatePhase {
    Ready,
    SessionDispatched,
    SessionReady,
    PutDispatched,
    Completed,
    Terminal,
}

/// No re-entry or re-creation of an ambiguous upload. One POST, one
/// whole-file anonymous PUT (the local cap is below Graph's 60MiB
/// fragment cap), no 202 resume, no 200 replacement, no finalization.
struct StrictFileCreateAttempt {
    target: StrictFileCreateTarget,
    phase: FileCreatePhase,
    signed: Option<StrictSignedUploadUrl>,
    terminal: Option<StrictFolderCreateError>,
}

impl StrictFileCreateAttempt {
    fn new(target: StrictFileCreateTarget) -> Self {
        Self {
            target,
            phase: FileCreatePhase::Ready,
            signed: None,
            terminal: None,
        }
    }

    fn stop(&mut self) -> StrictFolderCreateError {
        if self.phase == FileCreatePhase::Completed {
            return StrictFolderCreateError::Stopped;
        }
        let error = self
            .terminal
            .unwrap_or(if self.phase == FileCreatePhase::Ready {
                StrictFolderCreateError::Stopped
            } else {
                StrictFolderCreateError::Unconfirmed
            });
        self.phase = FileCreatePhase::Terminal;
        self.terminal = Some(error);
        self.signed = None;
        error
    }

    fn begin_session(
        &mut self,
        channel: &Value,
        original: &[Value],
        ancestors: &[Value],
        named_status: u16,
    ) -> Result<(String, Value)> {
        if self.phase != FileCreatePhase::Ready {
            return Err(self.stop());
        }
        if let Err(error) = self
            .target
            .verify_ancestry(channel, original, ancestors)
            .and_then(|_| admit_absent_name(named_status))
        {
            self.terminal = Some(error);
            return Err(self.stop());
        }
        self.phase = FileCreatePhase::SessionDispatched;
        self.terminal = Some(StrictFolderCreateError::Unconfirmed);
        Ok((self.target.session_path(), self.target.session_body()))
    }

    fn observe_session(&mut self, status: u16, body: &Value) -> Result<()> {
        if self.phase != FileCreatePhase::SessionDispatched {
            return Err(self.stop());
        }
        if status != 200 {
            if matches!(
                post_status(status, Some(body)),
                Err(StrictFolderCreateError::Conflict)
            ) {
                self.terminal = Some(StrictFolderCreateError::Conflict);
            }
            return Err(self.stop());
        }
        let signed =
            StrictSignedUploadUrl::from_session(&self.target, body).map_err(|_| self.stop())?;
        self.signed = Some(signed);
        self.phase = FileCreatePhase::SessionReady;
        Ok(())
    }

    fn begin_put(
        &mut self,
        size: usize,
        channel: &Value,
        original: &[Value],
        ancestors: &[Value],
    ) -> Result<(StrictSignedUploadUrl, String)> {
        if self.phase != FileCreatePhase::SessionReady
            || size as u64 != self.target.size
            || self
                .target
                .verify_ancestry(channel, original, ancestors)
                .is_err()
        {
            return Err(self.stop());
        }
        let Some(signed) = self.signed.take() else {
            return Err(self.stop());
        };
        self.phase = FileCreatePhase::PutDispatched;
        Ok((signed, self.target.content_range()))
    }

    fn finish(
        &mut self,
        status: u16,
        post: &Value,
        fresh: &Value,
        channel: &Value,
        original: &[Value],
        ancestors: &[Value],
    ) -> Result<StrictCreatedFile> {
        if self.phase != FileCreatePhase::PutDispatched {
            return Err(self.stop());
        }
        if status != 201 {
            if matches!(
                post_status(status, Some(post)),
                Err(StrictFolderCreateError::Conflict)
            ) {
                self.terminal = Some(StrictFolderCreateError::Conflict);
            }
            return Err(self.stop());
        }
        let result = verify_file_creation(&self.target, post, fresh).and_then(|receipt| {
            self.target
                .verify_ancestry(channel, original, ancestors)
                .map_err(|_| StrictFolderCreateError::Unconfirmed)?;
            Ok(receipt)
        });
        match result {
            Ok(receipt) => {
                self.phase = FileCreatePhase::Completed;
                self.terminal = None;
                Ok(receipt)
            }
            Err(_) => Err(self.stop()),
        }
    }
}

/// Sanitized immutable shape of the explicitly selected source. No source
/// paths, bytes, credentials or remote IDs. Core/UI will derive it from
/// the same confirmed local plan/ledger rather than accept arbitrary steps.
#[derive(Clone, Copy, Eq, PartialEq)]
enum PlannedImportKind {
    Directory,
    File { size: u64 },
}

struct PlannedImportNode {
    parent: Option<usize>,
    name: String,
    kind: PlannedImportKind,
}

struct StrictFolderImportPlan {
    nodes: Vec<PlannedImportNode>,
}

const MAX_PLANNED_NODES: usize = 500;
const MAX_PLANNED_DEPTH: usize = 16;
const MAX_PLANNED_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PLANNED_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

impl StrictFolderImportPlan {
    fn new(nodes: Vec<PlannedImportNode>) -> Result<Self> {
        if nodes.is_empty() || nodes.len() > MAX_PLANNED_NODES {
            return Err(StrictFolderCreateError::Limit);
        }
        let mut depths = Vec::<usize>::new();
        let mut relative_bytes = Vec::<usize>::new();
        let mut relative_units = Vec::<usize>::new();
        let mut names = HashSet::new();
        let mut total_bytes = 0u64;
        for (index, node) in nodes.iter().enumerate() {
            if !new_name(&node.name, index == 0) {
                return Err(StrictFolderCreateError::InvalidInput);
            }
            let (depth, bytes, units) = match node.parent {
                None if index == 0 && node.kind == PlannedImportKind::Directory => {
                    (1, node.name.len() + 1, node.name.encode_utf16().count() + 1)
                }
                Some(parent)
                    if parent < index && nodes[parent].kind == PlannedImportKind::Directory =>
                {
                    (
                        depths[parent] + 1,
                        relative_bytes[parent] + 1 + node.name.len(),
                        relative_units[parent] + 1 + node.name.encode_utf16().count(),
                    )
                }
                _ => return Err(StrictFolderCreateError::InvalidInput),
            };
            // Same conservative local relative limits; actual destination
            // prefix and SharePoint quota remain service-side checks.
            if depth > MAX_PLANNED_DEPTH || bytes > 2048 || units > 300 {
                return Err(StrictFolderCreateError::Limit);
            }
            depths.push(depth);
            relative_bytes.push(bytes);
            relative_units.push(units);
            let name_key: String = node
                .name
                .nfkc()
                .flat_map(char::to_uppercase)
                .nfkc()
                .collect();
            if !names.insert((node.parent, name_key)) {
                return Err(StrictFolderCreateError::Conflict);
            }
            if let PlannedImportKind::File { size } = node.kind {
                if size == 0 || size > MAX_PLANNED_FILE_BYTES {
                    return Err(StrictFolderCreateError::Limit);
                }
                total_bytes = total_bytes
                    .checked_add(size)
                    .ok_or(StrictFolderCreateError::Limit)?;
                if total_bytes > MAX_PLANNED_TOTAL_BYTES {
                    return Err(StrictFolderCreateError::Limit);
                }
            }
        }
        Ok(Self { nodes })
    }

    fn ancestor_indices(&self, index: usize) -> Option<Vec<usize>> {
        let mut parent = self.nodes.get(index)?.parent;
        let mut ancestors = Vec::new();
        while let Some(index) = parent {
            ancestors.push(index);
            parent = self.nodes.get(index)?.parent;
        }
        ancestors.reverse();
        Some(ancestors)
    }
}

/// Private operation-owned create authority. The opaque read-only anchor
/// can be cloned for observation, but only one operation may claim it.
/// This deliberately has no public constructor and no production caller.
/// A prepared or dispatched step cannot be replaced, reset or retried.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FolderCreatePhase {
    Ready(OriginalRevision),
    Prepared(OriginalRevision),
    Dispatched,
    Completed,
    Terminal,
}

pub(crate) struct FolderCreateOperation {
    anchor: FolderCreateAnchor,
    phase: FolderCreatePhase,
    terminal_error: Option<StrictFolderCreateError>,
    pending: Option<StrictFolderCreateTarget>,
    receipts: Vec<StrictCreatedFolder>,
    admitted_names: HashSet<(String, String)>,
    bound_plan: Option<StrictFolderImportPlan>,
}

impl FolderCreateOperation {
    /// Legacy unbound construction is solely for the existing synthetic
    /// pure/loopback tests, not a production authority.
    #[cfg(test)]
    fn new(anchor: FolderCreateAnchor) -> Result<Self> {
        Self::claim(anchor, None)
    }

    /// The mixed-file strict writer is not bound yet. Refuse an entire
    /// mixed tree before claiming the anchor or creating even its root.
    fn new_bound(anchor: FolderCreateAnchor, plan: StrictFolderImportPlan) -> Result<Self> {
        if plan
            .nodes
            .iter()
            .any(|node| node.kind != PlannedImportKind::Directory)
        {
            return Err(StrictFolderCreateError::Unsupported);
        }
        Self::claim(anchor, Some(plan))
    }

    fn claim(
        anchor: FolderCreateAnchor,
        bound_plan: Option<StrictFolderImportPlan>,
    ) -> Result<Self> {
        if anchor
            .claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(StrictFolderCreateError::Stopped);
        }
        Ok(Self {
            anchor,
            phase: FolderCreatePhase::Ready(OriginalRevision::Initial),
            terminal_error: None,
            pending: None,
            receipts: Vec::new(),
            admitted_names: HashSet::new(),
            bound_plan,
        })
    }

    pub(crate) fn expected_key(&self) -> (u64, u64) {
        self.anchor.key
    }

    pub(crate) fn matches_original_queue(&self, session: &Session) -> bool {
        self.anchor
            .queue
            .as_ref()
            .is_some_and(|queue| session.matches_original_folder_queue(queue))
    }

    pub(crate) fn is_prepared(&self) -> bool {
        self.prepared().is_some()
    }

    /// The caller names only previously verified folder IDs in outer-to-inner
    /// order. The exact receipts and the complete used-ID set are owned here,
    /// not supplied by the UI. Invalid admission stops the entire operation.
    fn prepare(&mut self, ancestor_ids: &[String], name: &str) -> Result<()> {
        if self.phase == FolderCreatePhase::Completed {
            return Err(StrictFolderCreateError::Stopped);
        }
        let FolderCreatePhase::Ready(revision) = self.phase else {
            return Err(self.stop());
        };
        self.phase = FolderCreatePhase::Terminal;
        let prepared = (|| {
            if let Some(plan) = self.bound_plan.as_ref() {
                let index = self.receipts.len();
                let node = plan
                    .nodes
                    .get(index)
                    .ok_or(StrictFolderCreateError::InvalidInput)?;
                if node.kind != PlannedImportKind::Directory || node.name != name {
                    return Err(StrictFolderCreateError::InvalidInput);
                }
                let expected = plan
                    .ancestor_indices(index)
                    .ok_or(StrictFolderCreateError::InvalidInput)?;
                if expected.len() != ancestor_ids.len()
                    || !expected.iter().zip(ancestor_ids).all(|(index, id)| {
                        self.receipts
                            .get(*index)
                            .is_some_and(|receipt| &receipt.item == id)
                    })
                {
                    return Err(StrictFolderCreateError::InvalidInput);
                }
            }
            let mut ancestors = Vec::new();
            if ancestor_ids.len() >= MAX_ANCESTORS || self.receipts.len() >= MAX_USED_IDS {
                return Err(StrictFolderCreateError::Limit);
            }
            // A selected local root is created once. Every subsequent folder
            // must descend from that exact verified root, never its sibling.
            match self.receipts.first() {
                Some(root) if ancestor_ids.first() != Some(&root.item) => {
                    return Err(StrictFolderCreateError::InvalidInput);
                }
                None if !ancestor_ids.is_empty() => {
                    return Err(StrictFolderCreateError::InvalidInput);
                }
                _ => {}
            }
            for id in ancestor_ids {
                let receipt = self
                    .receipts
                    .iter()
                    .find(|receipt| &receipt.item == id)
                    .ok_or(StrictFolderCreateError::InvalidInput)?;
                ancestors.push(receipt.clone());
            }
            let used: Vec<_> = self
                .receipts
                .iter()
                .map(|receipt| receipt.item.clone())
                .collect();
            let target = StrictFolderCreateTarget::new(&self.anchor, &ancestors, &used, name)?;
            let name_key: String = name.nfkc().flat_map(char::to_uppercase).nfkc().collect();
            if !self
                .admitted_names
                .insert((target.current_parent().into(), name_key))
            {
                return Err(StrictFolderCreateError::Conflict);
            }
            Ok(target)
        })();
        let target = match prepared {
            Ok(target) => target,
            Err(error) => return Err(self.fail_before_dispatch(error)),
        };
        self.pending = Some(target);
        self.phase = FolderCreatePhase::Prepared(revision);
        self.terminal_error = None;
        Ok(())
    }

    fn prepared(&self) -> Option<(&StrictFolderCreateTarget, OriginalRevision)> {
        let FolderCreatePhase::Prepared(revision) = self.phase else {
            return None;
        };
        Some((self.pending.as_ref()?, revision))
    }

    /// Only after the native caller has re-read the fixed original chain
    /// and exact previously created ancestors, and observed absence, may
    /// it move to dispatch. The caller must send the returned fixed request
    /// immediately under its one-shot write lane. This transition itself
    /// does not perform I/O or prove server-side atomicity.
    fn begin_dispatch(
        &mut self,
        channel_root: &Value,
        original_fixed: &[Value],
        ancestors: &[Value],
        named_status: u16,
    ) -> Result<&StrictFolderCreateTarget> {
        let FolderCreatePhase::Prepared(revision) = self.phase else {
            return Err(self.stop());
        };
        self.phase = FolderCreatePhase::Terminal;
        let admission = self
            .pending
            .as_ref()
            .ok_or(StrictFolderCreateError::Stopped)
            .and_then(|target| {
                verify_ancestry(target, channel_root, original_fixed, ancestors, revision)
            })
            .and_then(|_| admit_absent_name(named_status));
        if let Err(error) = admission {
            return Err(self.fail_before_dispatch(error));
        }
        self.phase = FolderCreatePhase::Dispatched;
        // Once dispatch may occur, preserve uncertainty until a recognized
        // conflict or exact independently verified receipt replaces it.
        self.terminal_error = Some(StrictFolderCreateError::Unconfirmed);
        self.pending
            .as_ref()
            .ok_or(StrictFolderCreateError::Unconfirmed)
    }

    /// Record only a recognized server conflict or a complete verified
    /// creation. After dispatch, missing, wrong or uncertain observations
    /// terminate without cleanup, adoption, replay or later steps.
    fn finish(
        &mut self,
        status: u16,
        post: Option<&Value>,
        fresh: Option<&Value>,
        channel_root: Option<&Value>,
        original_fixed: &[Value],
        ancestors: &[Value],
    ) -> Result<StrictCreatedFolder> {
        if self.phase != FolderCreatePhase::Dispatched {
            return Err(self.stop());
        }
        self.phase = FolderCreatePhase::Terminal;
        let target = self
            .pending
            .take()
            .ok_or(StrictFolderCreateError::Unconfirmed)?;
        if let Err(error) = post_status(status, post) {
            self.terminal_error = Some(error);
            return Err(error);
        }
        let unknown = || StrictFolderCreateError::Unconfirmed;
        verify_ancestry(
            &target,
            channel_root.ok_or_else(unknown)?,
            original_fixed,
            ancestors,
            OriginalRevision::Later,
        )
        .map_err(|_| unknown())?;
        let receipt = verify_creation(
            &target,
            post.ok_or_else(unknown)?,
            fresh.ok_or_else(unknown)?,
        )?;
        self.receipts.push(receipt.clone());
        self.phase = if self
            .bound_plan
            .as_ref()
            .is_some_and(|plan| self.receipts.len() == plan.nodes.len())
        {
            FolderCreatePhase::Completed
        } else {
            FolderCreatePhase::Ready(OriginalRevision::Later)
        };
        self.terminal_error = None;
        Ok(receipt)
    }

    pub(crate) fn fail_before_dispatch(
        &mut self,
        error: StrictFolderCreateError,
    ) -> StrictFolderCreateError {
        // Never replace a previously recorded terminal reason, especially
        // uncertainty after dispatch, with a later preflight error.
        if self.phase == FolderCreatePhase::Completed {
            return StrictFolderCreateError::Stopped;
        }
        if self.phase == FolderCreatePhase::Dispatched || self.terminal_error.is_some() {
            return self.stop();
        }
        self.phase = FolderCreatePhase::Terminal;
        self.terminal_error = Some(error);
        self.pending = None;
        error
    }

    pub(crate) fn stop(&mut self) -> StrictFolderCreateError {
        if self.phase == FolderCreatePhase::Completed {
            return StrictFolderCreateError::Stopped;
        }
        let error = self
            .terminal_error
            .unwrap_or(if self.phase == FolderCreatePhase::Dispatched {
                StrictFolderCreateError::Unconfirmed
            } else {
                StrictFolderCreateError::Stopped
            });
        self.phase = FolderCreatePhase::Terminal;
        self.terminal_error = Some(error);
        self.pending = None;
        error
    }
}

/// Fresh strict observations are transient and never logged or exported.
struct FolderStepObservation {
    channel_root: Value,
    original_fixed: Vec<Value>,
    ancestors: Vec<Value>,
}

async fn observe_step_ancestry(
    client: &reqwest::Client,
    session: &Session,
    key: (u64, u64),
    target: &StrictFolderCreateTarget,
    revision: OriginalRevision,
    cancelled: &AtomicBool,
    token: &str,
    deadline: Instant,
    base: &str,
    remaining: &mut usize,
) -> Result<FolderStepObservation> {
    let request = &target.anchor.original.request;
    let channel_root = get_original_json(
        client,
        &format!("{base}{}", request.channel_path()),
        token,
        session,
        key,
        cancelled,
        deadline,
        remaining,
    )
    .await?;
    let initial = revision == OriginalRevision::Initial;
    request.folders[0].verify(&channel_root, &request.origin_host, initial)?;
    let mut original_fixed = Vec::with_capacity(request.folders.len());
    for (expected, path) in request.folders.iter().zip(request.fixed_paths()) {
        let item = get_original_json(
            client,
            &format!("{base}{path}"),
            token,
            session,
            key,
            cancelled,
            deadline,
            remaining,
        )
        .await?;
        expected.verify(&item, &request.origin_host, initial)?;
        original_fixed.push(item);
    }
    let mut ancestors = Vec::with_capacity(target.ancestors.len());
    for expected in &target.ancestors {
        let path = fixed_item_path(&target.anchor.drive, &expected.item);
        let item = get_original_json(
            client,
            &format!("{base}{path}"),
            token,
            session,
            key,
            cancelled,
            deadline,
            remaining,
        )
        .await?;
        exact_folder(
            &item,
            &target.anchor.drive,
            &expected.item,
            &expected.parent,
            &expected.name,
            &target.anchor.origin_host,
        )?;
        ancestors.push(item);
    }
    verify_ancestry(target, &channel_root, &original_fixed, &ancestors, revision)?;
    Ok(FolderStepObservation {
        channel_root,
        original_fixed,
        ancestors,
    })
}

fn fixed_item_path(drive: &str, item: &str) -> String {
    format!("/v1.0/drives/{}/items/{}", encode(drive), encode(item))
}

/// Name absence is only admitted for a documented itemNotFound response,
/// never a redirect, arbitrary 404 page, denied or malformed response.
/// The conflictBehavior=fail POST is still the actual collision guard.
async fn observe_name_absence(
    client: &reqwest::Client,
    session: &Session,
    key: (u64, u64),
    target: &StrictFolderCreateTarget,
    cancelled: &AtomicBool,
    token: &str,
    deadline: Instant,
    base: &str,
    remaining: &mut usize,
) -> Result<()> {
    check(session, key, cancelled, deadline)?;
    let response = client
        .get(format!("{base}{}", target.named_path()))
        .bearer_auth(token)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .header(CACHE_CONTROL, "no-store")
        .send()
        .await
        .map_err(|_| StrictFolderCreateError::Unavailable)?;
    check(session, key, cancelled, deadline)?;
    let status = response.status().as_u16();
    admit_absent_name(status).map_err(|error| {
        if status == 401 {
            StrictFolderCreateError::Unauthorized
        } else {
            error
        }
    })?;
    let value = read_metadata_json(response, session, key, cancelled, deadline, remaining).await?;
    if !value
        .pointer("/error/code")
        .and_then(Value::as_str)
        .is_some_and(|code| code.eq_ignore_ascii_case("itemNotFound"))
    {
        return Err(StrictFolderCreateError::Changed);
    }
    Ok(())
}

enum FolderStepEvidence {
    Conflict(Value),
    Confirmed {
        post: Value,
        fresh: Value,
        ancestry: FolderStepObservation,
    },
}

/// Private fixed Graph wrapper, callable only with the original Session's
/// write-lane/token authority. The Session wrapper is not exposed to the
/// product or UI; immutable selected ledger binding remains required.
pub(crate) async fn create_folder_step(
    session: &Session,
    operation: &mut FolderCreateOperation,
    cancelled: &AtomicBool,
    permit: &crate::session::FolderCreateWritePermit<'_>,
) -> Result<StrictCreatedFolder> {
    if !operation.matches_original_queue(session) {
        return Err(operation.fail_before_dispatch(StrictFolderCreateError::Stopped));
    }
    let Some((token, deadline)) = permit.original_credentials(session, operation.expected_key())
    else {
        return Err(operation.fail_before_dispatch(StrictFolderCreateError::Stopped));
    };
    let client = strict_content::client()
        .ok_or_else(|| operation.fail_before_dispatch(StrictFolderCreateError::Unavailable))?;
    create_folder_step_from(
        &client, session, operation, cancelled, token, deadline, GRAPH,
    )
    .await
}

/// A single write step. The arbitrary-client/base seam is private and used
/// only by the synthetic loopback tests. Check original ancestry before
/// the name observation, then again immediately before dispatch. All reads,
/// including post verification, share one absolute deadline and body budget.
pub(crate) struct FolderStepDropGuard<'a> {
    operation: &'a mut FolderCreateOperation,
    completed: bool,
}
impl<'a> FolderStepDropGuard<'a> {
    pub(crate) fn new(operation: &'a mut FolderCreateOperation) -> Self {
        Self {
            operation,
            completed: false,
        }
    }

    pub(crate) fn operation(&mut self) -> &mut FolderCreateOperation {
        &mut *self.operation
    }

    pub(crate) fn complete(&mut self) {
        self.completed = true;
    }
}
impl Drop for FolderStepDropGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.operation.stop();
        }
    }
}

async fn create_folder_step_from(
    client: &reqwest::Client,
    session: &Session,
    operation: &mut FolderCreateOperation,
    cancelled: &AtomicBool,
    token: &str,
    deadline: Instant,
    base: &str,
) -> Result<StrictCreatedFolder> {
    let mut guard = FolderStepDropGuard {
        operation,
        completed: false,
    };
    let result = create_folder_step_inner(
        client,
        session,
        &mut *guard.operation,
        cancelled,
        token,
        deadline,
        base,
    )
    .await;
    guard.completed = true;
    result
}

async fn create_folder_step_inner(
    client: &reqwest::Client,
    session: &Session,
    operation: &mut FolderCreateOperation,
    cancelled: &AtomicBool,
    token: &str,
    deadline: Instant,
    base: &str,
) -> Result<StrictCreatedFolder> {
    let key = operation.anchor.key;
    let mut remaining = MAX_METADATA_TOTAL;
    let before = {
        let Some((target, revision)) = operation.prepared() else {
            return Err(operation.stop());
        };
        bounded(session, key, cancelled, deadline, async {
            observe_step_ancestry(
                client,
                session,
                key,
                target,
                revision,
                cancelled,
                token,
                deadline,
                base,
                &mut remaining,
            )
            .await?;
            observe_name_absence(
                client,
                session,
                key,
                target,
                cancelled,
                token,
                deadline,
                base,
                &mut remaining,
            )
            .await?;
            observe_step_ancestry(
                client,
                session,
                key,
                target,
                revision,
                cancelled,
                token,
                deadline,
                base,
                &mut remaining,
            )
            .await
        })
        .await
    };
    let before = match before {
        Ok(before) => before,
        Err(error) => return Err(operation.fail_before_dispatch(error)),
    };
    if let Err(error) = check(session, key, cancelled, deadline) {
        return Err(operation.fail_before_dispatch(error));
    }

    // From here even a lost response or cancellation is unconfirmed.
    // The operation is marked Dispatched before issuing the sole POST.
    let outcome = {
        let target = operation.begin_dispatch(
            &before.channel_root,
            &before.original_fixed,
            &before.ancestors,
            404,
        )?;
        bounded(session, key, cancelled, deadline, async {
            let response = client
                .post(format!("{base}{}", target.create_path()))
                .bearer_auth(token)
                .header(ACCEPT, "application/json")
                .header(ACCEPT_ENCODING, "identity")
                .header(CACHE_CONTROL, "no-store")
                .json(&target.body())
                .send()
                .await
                .map_err(|_| StrictFolderCreateError::Unconfirmed)?;
            check(session, key, cancelled, deadline)?;
            let status = response.status().as_u16();
            if !matches!(status, 201 | 409) {
                return Err(StrictFolderCreateError::Unconfirmed);
            }
            let post =
                read_metadata_json(response, session, key, cancelled, deadline, &mut remaining)
                    .await?;
            if status == 409 {
                return match post_status(status, Some(&post)) {
                    Err(StrictFolderCreateError::Conflict) => {
                        Ok(FolderStepEvidence::Conflict(post))
                    }
                    _ => Err(StrictFolderCreateError::Unconfirmed),
                };
            }
            let (id, _) = admit_creation_response(target, &post)?;
            let fresh = get_original_json(
                client,
                &format!("{base}{}", fixed_item_path(&target.anchor.drive, id)),
                token,
                session,
                key,
                cancelled,
                deadline,
                &mut remaining,
            )
            .await?;
            verify_creation(target, &post, &fresh)?;
            let ancestry = observe_step_ancestry(
                client,
                session,
                key,
                target,
                OriginalRevision::Later,
                cancelled,
                token,
                deadline,
                base,
                &mut remaining,
            )
            .await?;
            Ok(FolderStepEvidence::Confirmed {
                post,
                fresh,
                ancestry,
            })
        })
        .await
    };
    match outcome {
        Ok(FolderStepEvidence::Conflict(post)) => {
            operation.finish(409, Some(&post), None, None, &[], &[])
        }
        Ok(FolderStepEvidence::Confirmed {
            post,
            fresh,
            ancestry,
        }) => operation.finish(
            201,
            Some(&post),
            Some(&fresh),
            Some(&ancestry.channel_root),
            &ancestry.original_fixed,
            &ancestry.ancestors,
        ),
        Err(_) => Err(operation.stop()),
    }
}

/// Synthetic fixture for the Session's pre-I/O refusal and queue tests.
/// Not compiled into production and never supplies an actual tenant or token.
#[cfg(test)]
pub(crate) fn synthetic_prepared_folder_operation(
    session: &Session,
    key: (u64, u64),
) -> FolderCreateOperation {
    let identity =
        OriginalFolderIdentity::new("b!drive", "original", "parent", "General", "v1").unwrap();
    let web = "https://contoso.sharepoint.com/sites/demo";
    let request = OriginalFolderRequest::new(
        "01234567-89ab-cdef-0123-456789abcdef",
        "19:abc_def-123@thread.tacv2",
        &[identity],
        web,
    )
    .unwrap();
    let root = json!({
        "id":"original", "name":"General", "eTag":"v1", "folder":{"childCount":0},
        "parentReference":{"driveId":"b!drive","id":"parent"}, "webUrl":web,
    });
    let original = OriginalFolderChain::new(request, &root, std::slice::from_ref(&root)).unwrap();
    let mut operation = FolderCreateOperation::new(FolderCreateAnchor::new(
        key,
        original,
        Some(session.original_folder_queue_identity()),
    ))
    .unwrap();
    operation.prepare(&[], "Upload").unwrap();
    operation
}

#[cfg(test)]
mod tests {
    use super::*;
    const TEAM: &str = "01234567-89ab-cdef-0123-456789abcdef";
    const CHANNEL: &str = "19:abc_def-123@thread.tacv2";
    fn identity(id: &str, parent: &str, name: &str, tag: &str) -> OriginalFolderIdentity {
        OriginalFolderIdentity::new("b!drive", id, parent, name, tag).unwrap()
    }
    const ROOT_WEB: &str = "https://contoso.sharepoint.com/sites/demo/Shared%20Documents";
    fn verified_chain(
        team: &str,
        channel: &str,
        expected: &[OriginalFolderIdentity],
        channel_root: &Value,
        fixed: &[Value],
    ) -> Result<OriginalFolderChain> {
        OriginalFolderChain::new(
            OriginalFolderRequest::new(team, channel, expected, ROOT_WEB)?,
            channel_root,
            fixed,
        )
    }
    fn anchor() -> FolderCreateAnchor {
        let root = folder("original", "channel-parent", "Documents", "v1");
        let chain = verified_chain(
            TEAM,
            CHANNEL,
            &[identity("original", "channel-parent", "Documents", "v1")],
            &root,
            std::slice::from_ref(&root),
        )
        .unwrap();
        FolderCreateAnchor::new((1, 2), chain, None)
    }
    fn verify_single_root_ancestry(
        target: &StrictFolderCreateTarget,
        root: &Value,
        ancestors: &[Value],
        initial: bool,
    ) -> Result<()> {
        verify_ancestry(
            target,
            root,
            std::slice::from_ref(root),
            ancestors,
            if initial {
                OriginalRevision::Initial
            } else {
                OriginalRevision::Later
            },
        )
    }
    fn folder(id: &str, parent: &str, name: &str, tag: &str) -> Value {
        json!({"id":id,"name":name,"eTag":tag,"folder":{"childCount":0},"parentReference":{"driveId":"b!drive","id":parent},
            "webUrl":"https://contoso.sharepoint.com/sites/demo/Shared%20Documents"})
    }
    fn target() -> StrictFolderCreateTarget {
        StrictFolderCreateTarget::new(&anchor(), &[], &[], "New folder").unwrap()
    }

    fn file_protocol_fixture() -> (StrictFileCreateTarget, Value, Value) {
        let root = folder("original", "channel-parent", "Documents", "v1");
        let later = folder("original", "channel-parent", "Documents", "v2");
        let selected = folder("created", "original", "Upload", "new1");
        let mut operation = FolderCreateOperation::new(anchor()).unwrap();
        operation.prepare(&[], "Upload").unwrap();
        operation
            .begin_dispatch(&root, std::slice::from_ref(&root), &[], 404)
            .unwrap();
        let receipt = operation
            .finish(
                201,
                Some(&selected),
                Some(&selected),
                Some(&later),
                std::slice::from_ref(&later),
                &[],
            )
            .unwrap();
        let target = StrictFileCreateTarget::new(
            &operation.anchor,
            &[receipt],
            &["created".into()],
            "Rapport été.txt",
            3,
        )
        .unwrap();
        (target, later, selected)
    }

    fn file_session_value() -> Value {
        json!({"uploadUrl":"https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?guid=opaque%2Btest&overwrite=false"})
    }

    fn file_receipt_value() -> Value {
        json!({"id":"new-file", "name":"Rapport été.txt", "size":3, "eTag":"file-v1", "file":{},
            "parentReference":{"driveId":"b!drive","id":"created"}, "webUrl":"https://contoso.sharepoint.com/sites/demo/Shared%20Documents/Upload/Rapport%20%C3%A9t%C3%A9.txt"})
    }

    #[test]
    fn strict_file_create_protocol_fixes_create_only_path_body_and_whole_range() {
        let (target, _, _) = file_protocol_fixture();
        assert_eq!(
            target.session_path(),
            "/v1.0/drives/b%21drive/items/created:/Rapport%20%C3%A9t%C3%A9.txt:/createUploadSession?@microsoft.graph.conflictBehavior=fail"
        );
        assert_eq!(
            target.session_body(),
            json!({"item":{"name":"Rapport été.txt","@microsoft.graph.conflictBehavior":"fail"},"deferCommit":false})
        );
        assert_eq!(target.content_range(), "bytes 0-2/3");
        assert!(StrictFileCreateTarget::new(&target.parent.anchor, &[], &[], "x.txt", 1).is_err());
        assert!(
            StrictFileCreateTarget::new(
                &target.parent.anchor,
                &target.parent.ancestors,
                &["created".into()],
                "x.txt",
                0
            )
            .is_err()
        );
        assert!(
            StrictFileCreateTarget::new(
                &target.parent.anchor,
                &target.parent.ancestors,
                &["created".into()],
                "x.txt",
                MAX_PLANNED_FILE_BYTES + 1
            )
            .is_err()
        );
    }

    #[test]
    fn strict_file_create_protocol_signed_url_is_exact_same_origin_and_ephemeral() {
        let (target, _, _) = file_protocol_fixture();
        let raw = file_session_value();
        assert_eq!(
            StrictSignedUploadUrl::from_session(&target, &raw)
                .unwrap()
                .0
                .as_str(),
            raw["uploadUrl"].as_str().unwrap()
        );
        for bad in [
            "https://other.sharepoint.com/sites/demo/_api/v2.0/drives/d/items/i/uploadSession?x=1",
            "https://contoso.sharepoint.com:443/_api/v2.0/drives/d/items/i/uploadSession?x=1",
            "https://user@contoso.sharepoint.com/_api/v2.0/drives/d/items/i/uploadSession?x=1",
            "https://contoso.sharepoint.com/_api/v2.0/drives/d/items/i/uploadSession?x=1#fragment",
            "https://contoso.sharepoint.com/_api/v2.0/drives/d/items/i/uploadSession",
            "https://contoso.sharepoint.com/_api/v2.0/drives/d/items/i/uploadSession?x=%0A",
            "https://contoso.sharepoint.com/_api/v2.0/drives/d/items/i/uploadSession?x=%zz",
            "https://contoso.sharepoint.com/_api/v2.0/drives/d/items/i%2Fj/uploadSession?x=1",
            "https://contoso.sharepoint.com/_api/v2.0/drives/d/items/i/../uploadSession?x=1",
            "https://contoso.sharepoint.com/_api/v2.0/drives/d/items/i/content?x=1",
            "https://contoso.sharepoint.com/_layouts/15/download.aspx?x=1",
            "http://contoso.sharepoint.com/_api/v2.0/drives/d/items/i/uploadSession?x=1",
            "https://contoso.sharepoint.com/sites/other/_api/v2.0/drives/b!drive/items/created/uploadSession?overwrite=false",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/other/items/created/uploadSession?overwrite=false",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/other/uploadSession?overwrite=false",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/extra/uploadSession?overwrite=false",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?overwrite=true",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?overwrite=false&OVERWRITE=true",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?overwrite=false&overwrite=false",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?overwrite=false&@microsoft.graph.conflictBehavior=replace",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?overwrite=false;overwrite=true",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?%6Fverwrite=false",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?overwrite=%66alse",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?overwrite=false&%256Fverwrite=true",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?overwrite=false&token=a%26overwrite%3Dtrue",
            "https://contoso.sharepoint.com/sites/demo/_api/v2.0/drives/b!drive/items/created/uploadSession?overwrite=false&token=a%253Boverwrite%253Dtrue",
        ] {
            assert!(
                StrictSignedUploadUrl::from_session(&target, &json!({"uploadUrl":bad})).is_err(),
                "unexpected URL shape admitted"
            );
        }
    }

    fn file_attempt_to_put() -> (StrictFileCreateAttempt, Value, Value) {
        let (target, root, selected) = file_protocol_fixture();
        let mut attempt = StrictFileCreateAttempt::new(target);
        attempt
            .begin_session(
                &root,
                std::slice::from_ref(&root),
                std::slice::from_ref(&selected),
                404,
            )
            .unwrap();
        attempt.observe_session(200, &file_session_value()).unwrap();
        let (signed, range) = attempt
            .begin_put(
                3,
                &root,
                std::slice::from_ref(&root),
                std::slice::from_ref(&selected),
            )
            .unwrap();
        assert_eq!(range, "bytes 0-2/3");
        assert_eq!(signed.0.host_str(), Some("contoso.sharepoint.com"));
        assert!(attempt.signed.is_none());
        (attempt, root, selected)
    }

    #[test]
    fn strict_file_create_protocol_one_shot_accepts_only_exact_201_and_fresh_receipt() {
        let (mut attempt, root, selected) = file_attempt_to_put();
        let raw = file_receipt_value();
        let receipt = attempt
            .finish(
                201,
                &raw,
                &raw,
                &root,
                std::slice::from_ref(&root),
                std::slice::from_ref(&selected),
            )
            .unwrap();
        assert_eq!(receipt.item, "new-file");
        assert_eq!(receipt.e_tag, "file-v1");
        assert_eq!(receipt.size, 3);
        assert!(attempt.phase == FileCreatePhase::Completed);
        assert_eq!(attempt.stop(), StrictFolderCreateError::Stopped);
        assert!(attempt.phase == FileCreatePhase::Completed);
        assert!(
            attempt
                .begin_session(
                    &root,
                    std::slice::from_ref(&root),
                    std::slice::from_ref(&selected),
                    404
                )
                .is_err()
        );

        for status in [200, 202, 302, 401, 403, 404, 408, 412, 416, 429, 500] {
            let (mut attempt, root, selected) = file_attempt_to_put();
            assert!(matches!(
                attempt.finish(
                    status,
                    &raw,
                    &raw,
                    &root,
                    std::slice::from_ref(&root),
                    std::slice::from_ref(&selected)
                ),
                Err(StrictFolderCreateError::Unconfirmed)
            ));
            assert!(matches!(
                attempt.observe_session(200, &file_session_value()),
                Err(StrictFolderCreateError::Unconfirmed)
            ));
        }
        let (mut conflict, root, selected) = file_attempt_to_put();
        assert!(matches!(
            conflict.finish(
                409,
                &json!({"error":{"code":"nameAlreadyExists"}}),
                &raw,
                &root,
                std::slice::from_ref(&root),
                std::slice::from_ref(&selected)
            ),
            Err(StrictFolderCreateError::Conflict)
        ));

        for (field, value) in [
            ("id", json!("created")),
            ("name", json!("renamed.txt")),
            ("size", json!(4)),
            ("eTag", json!("*")),
            ("folder", json!({})),
            ("root", json!({})),
            ("remoteItem", json!({})),
            ("file", Value::Null),
            ("parentReference", json!({"driveId":"b!drive","id":"wrong"})),
            ("webUrl", json!("https://other.sharepoint.com/x")),
        ] {
            let (mut attempt, root, selected) = file_attempt_to_put();
            let mut bad = raw.clone();
            bad[field] = value;
            assert!(matches!(
                attempt.finish(
                    201,
                    &raw,
                    &bad,
                    &root,
                    std::slice::from_ref(&root),
                    std::slice::from_ref(&selected)
                ),
                Err(StrictFolderCreateError::Unconfirmed)
            ));
            assert!(matches!(
                attempt.finish(
                    201,
                    &raw,
                    &raw,
                    &root,
                    std::slice::from_ref(&root),
                    std::slice::from_ref(&selected)
                ),
                Err(StrictFolderCreateError::Unconfirmed)
            ));
        }
    }

    #[test]
    fn strict_file_create_protocol_never_replays_or_puts_changed_target_or_wrong_size() {
        let (target, root, selected) = file_protocol_fixture();
        let mut attempt = StrictFileCreateAttempt::new(target);
        assert!(matches!(
            attempt.begin_session(
                &root,
                std::slice::from_ref(&root),
                std::slice::from_ref(&selected),
                200
            ),
            Err(StrictFolderCreateError::Conflict)
        ));
        assert!(
            attempt
                .begin_session(
                    &root,
                    std::slice::from_ref(&root),
                    std::slice::from_ref(&selected),
                    404
                )
                .is_err()
        );
        for (size, changed) in [(2, 0), (3, 1), (3, 2)] {
            let (target, root, selected) = file_protocol_fixture();
            let mut attempt = StrictFileCreateAttempt::new(target);
            attempt
                .begin_session(
                    &root,
                    std::slice::from_ref(&root),
                    std::slice::from_ref(&selected),
                    404,
                )
                .unwrap();
            attempt.observe_session(200, &file_session_value()).unwrap();
            let mut crumb = selected.clone();
            if changed == 1 {
                crumb["parentReference"]["id"] = json!("moved");
            }
            if changed == 2 {
                crumb["webUrl"] = json!("https://contoso.sharepoint.com/sites/other/Upload");
            }
            assert!(matches!(
                attempt.begin_put(
                    size,
                    &root,
                    std::slice::from_ref(&root),
                    std::slice::from_ref(&crumb)
                ),
                Err(StrictFolderCreateError::Unconfirmed)
            ));
            assert!(attempt.signed.is_none());
            assert!(
                attempt
                    .begin_put(
                        3,
                        &root,
                        std::slice::from_ref(&root),
                        std::slice::from_ref(&selected)
                    )
                    .is_err()
            );
        }
        let (mut attempt, root, selected) = file_attempt_to_put();
        assert!(matches!(
            attempt.begin_put(
                3,
                &root,
                std::slice::from_ref(&root),
                std::slice::from_ref(&selected)
            ),
            Err(StrictFolderCreateError::Unconfirmed)
        ));
    }

    fn planned_directory(parent: Option<usize>, name: &str) -> PlannedImportNode {
        PlannedImportNode {
            parent,
            name: name.into(),
            kind: PlannedImportKind::Directory,
        }
    }

    fn planned_file(parent: usize, name: &str, size: u64) -> PlannedImportNode {
        PlannedImportNode {
            parent: Some(parent),
            name: name.into(),
            kind: PlannedImportKind::File { size },
        }
    }

    #[test]
    fn strict_folder_bound_plan_rejects_invalid_hierarchy_aliases_and_limits() {
        for nodes in [
            vec![planned_file(0, "root.txt", 1)],
            vec![
                planned_directory(None, "Root"),
                planned_directory(None, "Sibling"),
            ],
            vec![
                planned_directory(None, "Root"),
                planned_file(0, "a.txt", 1),
                planned_directory(Some(1), "Child"),
            ],
            vec![
                planned_directory(None, "Root"),
                planned_directory(Some(2), "Child"),
            ],
            vec![
                planned_directory(None, "Root"),
                planned_directory(Some(0), "Data"),
                planned_directory(Some(0), "ＤＡＴＡ"),
            ],
            vec![
                planned_directory(None, "Root"),
                planned_file(0, "empty.txt", 0),
            ],
            vec![
                planned_directory(None, "Root"),
                planned_file(0, "large.txt", MAX_PLANNED_FILE_BYTES + 1),
            ],
        ] {
            assert!(StrictFolderImportPlan::new(nodes).is_err());
        }
        let mut deep = vec![planned_directory(None, "Root")];
        for index in 1..=MAX_PLANNED_DEPTH {
            deep.push(planned_directory(Some(index - 1), "D"));
        }
        assert!(matches!(
            StrictFolderImportPlan::new(deep),
            Err(StrictFolderCreateError::Limit)
        ));
        let mut large = vec![planned_directory(None, "Root")];
        for index in 0..5 {
            large.push(planned_file(
                0,
                &format!("file-{index}.txt"),
                MAX_PLANNED_FILE_BYTES,
            ));
        }
        assert!(matches!(
            StrictFolderImportPlan::new(large),
            Err(StrictFolderCreateError::Limit)
        ));
        // Include each component's separator, even the selected root, to
        // match the local plan accounting exactly at 300 UTF-16 units.
        assert!(
            StrictFolderImportPlan::new(vec![
                planned_directory(None, &"a".repeat(149)),
                planned_directory(Some(0), &"b".repeat(149))
            ])
            .is_ok()
        );
        assert!(matches!(
            StrictFolderImportPlan::new(vec![
                planned_directory(None, &"a".repeat(149)),
                planned_directory(Some(0), &"b".repeat(150))
            ]),
            Err(StrictFolderCreateError::Limit)
        ));
    }

    #[test]
    fn strict_folder_bound_plan_refuses_mixed_tree_before_claim_or_root_write() {
        let anchor = anchor();
        let mixed = StrictFolderImportPlan::new(vec![
            planned_directory(None, "Upload"),
            planned_file(0, "file.txt", 4),
        ])
        .unwrap();
        assert!(matches!(
            FolderCreateOperation::new_bound(anchor.clone(), mixed),
            Err(StrictFolderCreateError::Unsupported)
        ));
        let dirs = StrictFolderImportPlan::new(vec![planned_directory(None, "Upload")]).unwrap();
        let mut operation = FolderCreateOperation::new_bound(anchor, dirs).unwrap();
        operation.prepare(&[], "Upload").unwrap();
        assert!(operation.prepared().is_some());
    }

    #[test]
    fn strict_folder_bound_operation_accepts_only_exact_planned_next_directory_and_parent() {
        let plan = || {
            StrictFolderImportPlan::new(vec![
                planned_directory(None, "Upload"),
                planned_directory(Some(0), "First"),
                planned_directory(Some(0), "Second"),
                planned_directory(Some(1), "Child"),
            ])
            .unwrap()
        };
        let mut wrong = FolderCreateOperation::new_bound(anchor(), plan()).unwrap();
        assert_eq!(
            wrong.prepare(&[], "Not Upload"),
            Err(StrictFolderCreateError::InvalidInput)
        );
        assert!(wrong.prepare(&[], "Upload").is_err());

        let root = folder("original", "channel-parent", "Documents", "v1");
        let later = folder("original", "channel-parent", "Documents", "v2");
        let uploaded = folder("created", "original", "Upload", "new1");
        let begin_root = || {
            let mut operation = FolderCreateOperation::new_bound(anchor(), plan()).unwrap();
            operation.prepare(&[], "Upload").unwrap();
            operation
                .begin_dispatch(&root, std::slice::from_ref(&root), &[], 404)
                .unwrap();
            operation
                .finish(
                    201,
                    Some(&uploaded),
                    Some(&uploaded),
                    Some(&later),
                    std::slice::from_ref(&later),
                    &[],
                )
                .unwrap();
            operation
        };
        let mut wrong_next = begin_root();
        assert_eq!(
            wrong_next.prepare(&["created".into()], "Second"),
            Err(StrictFolderCreateError::InvalidInput)
        );
        assert!(wrong_next.prepare(&["created".into()], "First").is_err());

        let begin_children = || {
            let mut operation = begin_root();
            for (name, id) in [("First", "first"), ("Second", "second")] {
                operation.prepare(&["created".into()], name).unwrap();
                operation
                    .begin_dispatch(
                        &later,
                        std::slice::from_ref(&later),
                        std::slice::from_ref(&uploaded),
                        404,
                    )
                    .unwrap();
                let created = folder(id, "created", name, "new2");
                operation
                    .finish(
                        201,
                        Some(&created),
                        Some(&created),
                        Some(&later),
                        std::slice::from_ref(&later),
                        std::slice::from_ref(&uploaded),
                    )
                    .unwrap();
            }
            operation
        };
        for wrong_ancestors in [
            ["created".into(), "second".into()],
            ["first".into(), "created".into()],
        ] {
            let mut wrong = begin_children();
            assert_eq!(
                wrong.prepare(&wrong_ancestors, "Child"),
                Err(StrictFolderCreateError::InvalidInput)
            );
            assert_eq!(wrong.phase, FolderCreatePhase::Terminal);
            assert!(
                wrong
                    .prepare(&["created".into(), "first".into()], "Child")
                    .is_err()
            );
        }
        let mut correct = begin_children();
        let first = folder("first", "created", "First", "new2");
        let ancestors = [uploaded.clone(), first];
        correct
            .prepare(&["created".into(), "first".into()], "Child")
            .unwrap();
        correct
            .begin_dispatch(&later, std::slice::from_ref(&later), &ancestors, 404)
            .unwrap();
        let child = folder("child", "first", "Child", "new3");
        correct
            .finish(
                201,
                Some(&child),
                Some(&child),
                Some(&later),
                std::slice::from_ref(&later),
                &ancestors,
            )
            .unwrap();
        assert_eq!(correct.receipts.len(), 4);
        assert_eq!(correct.phase, FolderCreatePhase::Completed);
        assert_eq!(
            correct.prepare(&["created".into()], "Extra"),
            Err(StrictFolderCreateError::Stopped)
        );
        assert_eq!(correct.stop(), StrictFolderCreateError::Stopped);
        assert_eq!(correct.phase, FolderCreatePhase::Completed);
        assert_eq!(correct.receipts.len(), 4);
        assert!(correct.prepared().is_none());
    }

    #[test]
    fn strict_folder_create_operation_claims_anchor_and_advances_only_verified_steps() {
        let anchor = anchor();
        let mut operation = FolderCreateOperation::new(anchor.clone()).unwrap();
        assert!(matches!(
            FolderCreateOperation::new(anchor),
            Err(StrictFolderCreateError::Stopped)
        ));
        assert_eq!(
            operation.phase,
            FolderCreatePhase::Ready(OriginalRevision::Initial)
        );
        let root = folder("original", "channel-parent", "Documents", "v1");
        operation.prepare(&[], "Upload").unwrap();
        let (target, revision) = operation.prepared().unwrap();
        assert_eq!(revision, OriginalRevision::Initial);
        assert!(target.create_path().contains("/items/original/children"));
        operation
            .begin_dispatch(&root, std::slice::from_ref(&root), &[], 404)
            .unwrap();
        assert!(operation.prepared().is_none());

        let created = folder("created", "original", "Upload", "new1");
        let later_root = folder("original", "channel-parent", "Documents", "v2");
        let receipt = operation
            .finish(
                201,
                Some(&created),
                Some(&created),
                Some(&later_root),
                std::slice::from_ref(&later_root),
                &[],
            )
            .unwrap();
        assert_eq!(receipt.item_id(), "created");
        assert_eq!(
            operation.phase,
            FolderCreatePhase::Ready(OriginalRevision::Later)
        );
        let ancestors = ["created".into()];
        operation.prepare(&ancestors, "Child").unwrap();
        let (target, revision) = operation.prepared().unwrap();
        assert_eq!(revision, OriginalRevision::Later);
        assert!(target.create_path().contains("/items/created/children"));
        let changed_parent = folder("created", "original", "Upload", "new2");
        operation
            .begin_dispatch(
                &later_root,
                std::slice::from_ref(&later_root),
                std::slice::from_ref(&changed_parent),
                404,
            )
            .unwrap();
        let child = folder("child", "created", "Child", "child1");
        operation
            .finish(
                201,
                Some(&child),
                Some(&child),
                Some(&later_root),
                std::slice::from_ref(&later_root),
                std::slice::from_ref(&changed_parent),
            )
            .unwrap();
        assert_eq!(operation.receipts.len(), 2);

        // A compatibility/case alias in the same parent cannot be admitted
        // again even when a caller asks for a fresh step after success.
        assert_eq!(
            operation.prepare(&ancestors, "ＣＨＩＬＤ"),
            Err(StrictFolderCreateError::Conflict)
        );
        assert_eq!(operation.phase, FolderCreatePhase::Terminal);
        assert_eq!(operation.stop(), StrictFolderCreateError::Conflict);
        assert_eq!(
            operation.prepare(&[], "Unrelated"),
            Err(StrictFolderCreateError::Conflict)
        );
    }

    #[test]
    fn strict_folder_create_operation_refuses_second_root_and_parent_outside_selected_tree() {
        let root = folder("original", "channel-parent", "Documents", "v1");
        let start = || {
            let mut operation = FolderCreateOperation::new(anchor()).unwrap();
            operation.prepare(&[], "Upload").unwrap();
            operation
                .begin_dispatch(&root, std::slice::from_ref(&root), &[], 404)
                .unwrap();
            let created = folder("created", "original", "Upload", "new1");
            operation
                .finish(
                    201,
                    Some(&created),
                    Some(&created),
                    Some(&root),
                    std::slice::from_ref(&root),
                    &[],
                )
                .unwrap();
            operation
        };
        let mut sibling = start();
        assert_eq!(
            sibling.prepare(&[], "Sibling"),
            Err(StrictFolderCreateError::InvalidInput)
        );
        assert_eq!(sibling.phase, FolderCreatePhase::Terminal);
        assert!(sibling.prepare(&["created".into()], "Child").is_err());
        let mut outside = start();
        assert_eq!(
            outside.prepare(&["original".into()], "Sibling"),
            Err(StrictFolderCreateError::InvalidInput)
        );
        assert_eq!(outside.phase, FolderCreatePhase::Terminal);
    }

    #[test]
    fn strict_folder_create_operation_refuses_unverified_parent_initial_change_and_duplicate_dispatch()
     {
        let mut unknown = FolderCreateOperation::new(anchor()).unwrap();
        assert_eq!(
            unknown.prepare(&["unverified".into()], "Child"),
            Err(StrictFolderCreateError::InvalidInput)
        );
        assert_eq!(unknown.phase, FolderCreatePhase::Terminal);

        let mut changed = FolderCreateOperation::new(anchor()).unwrap();
        changed.prepare(&[], "Upload").unwrap();
        let root = folder("original", "channel-parent", "Documents", "changed");
        assert!(matches!(
            changed.begin_dispatch(&root, std::slice::from_ref(&root), &[], 404),
            Err(StrictFolderCreateError::Changed)
        ));
        assert_eq!(changed.phase, FolderCreatePhase::Terminal);
        assert!(changed.prepared().is_none());

        let root = folder("original", "channel-parent", "Documents", "v1");
        let mut occupied = FolderCreateOperation::new(anchor()).unwrap();
        occupied.prepare(&[], "Upload").unwrap();
        assert!(matches!(
            occupied.begin_dispatch(&root, std::slice::from_ref(&root), &[], 200),
            Err(StrictFolderCreateError::Conflict)
        ));
        assert_eq!(occupied.stop(), StrictFolderCreateError::Conflict);
        assert_eq!(
            occupied.prepare(&[], "Upload"),
            Err(StrictFolderCreateError::Conflict)
        );

        let mut duplicate = FolderCreateOperation::new(anchor()).unwrap();
        duplicate.prepare(&[], "Upload").unwrap();
        duplicate
            .begin_dispatch(&root, std::slice::from_ref(&root), &[], 404)
            .unwrap();
        assert!(matches!(
            duplicate.begin_dispatch(&root, std::slice::from_ref(&root), &[], 404),
            Err(StrictFolderCreateError::Unconfirmed)
        ));
        assert_eq!(duplicate.phase, FolderCreatePhase::Terminal);
        assert!(duplicate.pending.is_none());
        assert!(duplicate.receipts.is_empty());
    }

    #[test]
    fn strict_folder_create_operation_stops_after_cancel_conflict_and_uncertain_receipt() {
        let root = folder("original", "channel-parent", "Documents", "v1");
        let mut earlier = FolderCreateOperation::new(anchor()).unwrap();
        earlier.prepare(&[], "Upload").unwrap();
        assert_eq!(earlier.stop(), StrictFolderCreateError::Stopped);
        assert!(earlier.prepare(&[], "Upload").is_err());

        let start = || {
            let mut operation = FolderCreateOperation::new(anchor()).unwrap();
            operation.prepare(&[], "Upload").unwrap();
            operation
                .begin_dispatch(&root, std::slice::from_ref(&root), &[], 404)
                .unwrap();
            operation
        };
        let mut cancelled = start();
        assert_eq!(cancelled.stop(), StrictFolderCreateError::Unconfirmed);
        assert!(cancelled.prepare(&[], "Upload").is_err());

        let mut conflict = start();
        let body = json!({"error":{"code":"nameAlreadyExists"}});
        assert!(matches!(
            conflict.finish(409, Some(&body), None, None, &[], &[]),
            Err(StrictFolderCreateError::Conflict)
        ));
        assert_eq!(conflict.phase, FolderCreatePhase::Terminal);
        assert!(conflict.receipts.is_empty());

        let created = folder("created", "original", "Upload", "new1");
        let wrong = folder("created", "another-parent", "Upload", "new1");
        let mut uncertain = start();
        assert!(matches!(
            uncertain.finish(
                201,
                Some(&created),
                Some(&wrong),
                Some(&root),
                std::slice::from_ref(&root),
                &[]
            ),
            Err(StrictFolderCreateError::Unconfirmed)
        ));
        assert_eq!(uncertain.phase, FolderCreatePhase::Terminal);
        assert!(uncertain.receipts.is_empty());
        assert!(uncertain.prepare(&[], "Upload").is_err());

        let moved_root = folder("original", "wrong-parent", "Documents", "v2");
        let mut moved = start();
        assert!(matches!(
            moved.finish(
                201,
                Some(&created),
                Some(&created),
                Some(&moved_root),
                std::slice::from_ref(&moved_root),
                &[]
            ),
            Err(StrictFolderCreateError::Unconfirmed)
        ));
        assert!(moved.receipts.is_empty());
    }

    #[test]
    fn strict_folder_create_fixed_fail_request_and_absence_classification() {
        let target = target();
        assert_eq!(
            target.create_path(),
            "/v1.0/drives/b%21drive/items/original/children?@microsoft.graph.conflictBehavior=fail"
        );
        assert_eq!(
            target.named_path(),
            "/v1.0/drives/b%21drive/items/original:/New%20folder"
        );
        assert_eq!(
            target.body(),
            json!({"name":"New folder","folder":{},"@microsoft.graph.conflictBehavior":"fail"})
        );
        assert_eq!(admit_absent_name(404), Ok(()));
        assert_eq!(
            admit_absent_name(200),
            Err(StrictFolderCreateError::Conflict)
        );
        assert_eq!(
            admit_absent_name(302),
            Err(StrictFolderCreateError::Unavailable)
        );
        assert_eq!(post_status(201, None), Ok(()));
        assert_eq!(
            post_status(409, Some(&json!({"error":{"code":"nameAlreadyExists"}}))),
            Err(StrictFolderCreateError::Conflict)
        );
        for status in [200, 202, 204, 302, 400, 403, 409, 412, 500] {
            assert_eq!(
                post_status(status, None),
                Err(StrictFolderCreateError::Unconfirmed)
            );
        }
        for name in [
            "..",
            "Folder/child",
            "~$Temp",
            "_vti_data",
            "COM0",
            "desktop.ini",
            "#name",
            "Forms",
            "bad\u{202e}name",
            "bad\u{061c}name",
            "bad\u{00ad}name",
            "Ｆｏｒｍｓ",
            "％name",
            "folder／child",
            "ＣＯＮ",
        ] {
            assert!(StrictFolderCreateTarget::new(&anchor(), &[], &[], name).is_err());
        }
        assert!(OriginalFolderIdentity::new("b!drive", "root", "root", "Documents", "v").is_err());
        let mut person = folder("original", "parent", "Documents", "v");
        person["webUrl"] = json!("https://contoso-my.sharepoint.com/Documents");
        assert!(
            verified_chain(
                TEAM,
                CHANNEL,
                &[identity("original", "parent", "Documents", "v")],
                &person,
                std::slice::from_ref(&person),
            )
            .is_err()
        );
    }

    #[test]
    fn strict_folder_create_requires_exact_ordinary_ancestry_and_fresh_initial_tag() {
        let target = target();
        let root = folder("original", "channel-parent", "Documents", "v1");
        assert_eq!(
            verify_single_root_ancestry(&target, &root, &[], true),
            Ok(())
        );
        let changed = folder("original", "channel-parent", "Documents", "v2");
        assert_eq!(
            verify_single_root_ancestry(&target, &changed, &[], true),
            Err(StrictFolderCreateError::Changed)
        );
        assert_eq!(
            verify_single_root_ancestry(&target, &changed, &[], false),
            Ok(())
        );
        let created = folder("generated", "original", "New folder", "v3");
        let receipt = verify_creation(&target, &created, &created).unwrap();
        let child = StrictFolderCreateTarget::new(
            &target.anchor,
            &[receipt.clone()],
            &["generated".into()],
            "Child",
        )
        .unwrap();
        assert_eq!(child.current_parent(), "generated");
        assert!(
            StrictFolderCreateTarget::new(
                &anchor(),
                &[receipt.clone()],
                &["generated".into()],
                "Child"
            )
            .is_err()
        );
        assert!(
            StrictFolderCreateTarget::new(
                &target.anchor.clone(),
                &[receipt],
                &["generated".into()],
                "Forms"
            )
            .is_ok()
        );
        let sibling =
            StrictFolderCreateTarget::new(&target.anchor, &[], &["generated".into()], "Other")
                .unwrap();
        assert_eq!(
            verify_single_root_ancestry(&sibling, &changed, &[], false),
            Ok(())
        );
        assert_eq!(
            verify_single_root_ancestry(&sibling, &changed, &[], true),
            Err(StrictFolderCreateError::Changed)
        );
        for unsafe_path in [
            "https://contoso.sharepoint.com//",
            "https://contoso.sharepoint.com/sites/demo//",
            "https://contoso.sharepoint.com/personal/user",
            "https://contoso.sharepoint.com/%70ersonal/user",
            "https://contoso.sharepoint.com/sites/../personal",
            "https://contoso.sharepoint.com/sites/a%2Fb",
            "https://contoso.sharepoint.com/sites/a%252Fb",
            "https://contoso.sharepoint.com/sites/%zz",
        ] {
            assert!(origin(unsafe_path).is_err());
        }
        assert_eq!(
            verify_single_root_ancestry(
                &child,
                &changed,
                &[folder("generated", "original", "New folder", "v4")],
                false
            ),
            Ok(())
        );
        let moved = folder("generated", "foreign", "New folder", "v4");
        assert_eq!(
            verify_single_root_ancestry(&child, &changed, &[moved], false),
            Err(StrictFolderCreateError::Changed)
        );
        let mut foreign = folder("generated", "original", "New folder", "v4");
        foreign["webUrl"] = json!("https://other.sharepoint.com/sites/demo/Shared%20Documents");
        assert_eq!(
            verify_single_root_ancestry(&child, &changed, &[foreign], false),
            Err(StrictFolderCreateError::Changed)
        );
    }

    #[test]
    fn strict_folder_create_verified_receipt_requires_distinct_exact_empty_folder() {
        let target = target();
        let actual = folder("newid", "original", "New folder", "created");
        let receipt = verify_creation(&target, &actual, &actual).unwrap();
        assert_eq!(receipt.item_id(), "newid");
        assert_eq!(receipt.parent_id(), "original");
        assert_eq!(receipt.creation_e_tag(), "created");
        let mut sparse = actual.clone();
        sparse.as_object_mut().unwrap().remove("parentReference");
        sparse.as_object_mut().unwrap().remove("webUrl");
        assert!(verify_creation(&target, &sparse, &actual).is_ok());
        for (field, value) in [
            ("id", json!("original")),
            ("name", json!("Renamed")),
            ("file", json!({})),
            ("size", json!(1)),
            ("folder", json!({"childCount":1})),
            ("eTag", json!("other")),
            (
                "parentReference",
                json!({"driveId":"foreign","id":"original"}),
            ),
            ("remoteItem", json!({})),
            ("webUrl", json!("https://other.sharepoint.com/")),
        ] {
            let mut changed = actual.clone();
            changed[field] = value;
            assert_eq!(
                verify_creation(&target, &actual, &changed).unwrap_err(),
                StrictFolderCreateError::Unconfirmed
            );
        }
        let used =
            StrictFolderCreateTarget::new(&anchor(), &[], &["newid".into()], "New folder").unwrap();
        assert_eq!(
            verify_creation(&used, &actual, &actual).unwrap_err(),
            StrictFolderCreateError::Unconfirmed
        );
    }
    #[test]
    fn strict_folder_create_original_chain_rejects_moved_aliased_and_wrong_channel_root() {
        let root = folder("channelroot", "libraryroot", "General", "r1");
        let middle = folder("middle", "channelroot", "Projects", "m1");
        let dest = folder("destination", "middle", "Current", "d1");
        let expected = [
            identity("channelroot", "libraryroot", "General", "r1"),
            identity("middle", "channelroot", "Projects", "m1"),
            identity("destination", "middle", "Current", "d1"),
        ];
        let fixed = vec![root.clone(), middle.clone(), dest.clone()];
        let chain = verified_chain(TEAM, CHANNEL, &expected, &root, &fixed).unwrap();
        assert_eq!(
            chain.request.channel_path(),
            format!("/v1.0/teams/{TEAM}/channels/19%3Aabc_def-123%40thread.tacv2/filesFolder")
        );
        assert_eq!(
            chain.request.fixed_paths(),
            [
                "/v1.0/drives/b%21drive/items/channelroot",
                "/v1.0/drives/b%21drive/items/middle",
                "/v1.0/drives/b%21drive/items/destination",
            ]
        );
        let anchor = FolderCreateAnchor::new((1, 2), chain.clone(), None);
        let target = StrictFolderCreateTarget::new(&anchor, &[], &[], "New folder").unwrap();
        assert_eq!(
            verify_ancestry(&target, &root, &fixed, &[], OriginalRevision::Initial),
            Ok(())
        );
        assert_eq!(
            verify_ancestry(&target, &root, &fixed[..2], &[], OriginalRevision::Later),
            Err(StrictFolderCreateError::Changed)
        );
        let other_channel = folder("other", "libraryroot", "General", "r1");
        assert_eq!(
            verify_ancestry(
                &target,
                &other_channel,
                &fixed,
                &[],
                OriginalRevision::Later
            ),
            Err(StrictFolderCreateError::Changed)
        );
        for (index, field, value) in [
            (0, "root", json!({})),
            (
                1,
                "parentReference",
                json!({"driveId":"b!drive","id":"other"}),
            ),
            (1, "remoteItem", json!({})),
            (1, "package", json!({})),
            (1, "name", json!("Renamed")),
            (
                2,
                "parentReference",
                json!({"driveId":"foreign","id":"middle"}),
            ),
            (
                2,
                "webUrl",
                json!("https://foreign.sharepoint.com/sites/demo"),
            ),
        ] {
            let mut altered = fixed.clone();
            altered[index][field] = value;
            assert_eq!(
                verify_ancestry(&target, &root, &altered, &[], OriginalRevision::Later),
                Err(StrictFolderCreateError::Changed)
            );
        }
        let mut changed = fixed.clone();
        changed[2]["eTag"] = json!("d2");
        assert_eq!(
            verify_ancestry(&target, &root, &changed, &[], OriginalRevision::Initial),
            Err(StrictFolderCreateError::Changed)
        );
        assert_eq!(
            verify_ancestry(&target, &root, &changed, &[], OriginalRevision::Later),
            Ok(())
        );
        for id in ["libraryroot", "channelroot", "middle", "destination"] {
            assert!(
                StrictFolderCreateTarget::new(&anchor, &[], &[id.into()], "New folder").is_err()
            );
            let reused = folder(id, "destination", "New folder", "new");
            assert!(verify_creation(&target, &reused, &reused).is_err());
        }
    }

    #[test]
    fn strict_folder_create_original_chain_validates_path_grammar_and_expected_contiguity() {
        let root = folder("channelroot", "libraryroot", "General", "r1");
        let child = folder("child", "channelroot", "Projects", "m1");
        let expected = [
            identity("channelroot", "libraryroot", "General", "r1"),
            identity("child", "channelroot", "Projects", "m1"),
        ];
        let fixed = [root.clone(), child];
        for channel in [
            "",
            "19:abc/def@thread.tacv2",
            "19:abc%2Fdef@thread.tacv2",
            "19:@thread.tacv2",
            "19:abc@thread.tacv2?foo=bar",
        ] {
            assert!(verified_chain(TEAM, channel, &expected, &root, &fixed).is_err());
        }
        assert!(verified_chain("not-a-guid", CHANNEL, &expected, &root, &fixed).is_err());
        let bad = [
            expected[0].clone(),
            identity("child", "other", "Projects", "m1"),
        ];
        assert!(verified_chain(TEAM, CHANNEL, &bad, &root, &fixed).is_err());
        let cycle = [
            expected[0].clone(),
            identity("libraryroot", "channelroot", "Projects", "m1"),
        ];
        assert!(verified_chain(TEAM, CHANNEL, &cycle, &root, &fixed).is_err());
        let mut foreign_root = root.clone();
        foreign_root["webUrl"] = json!("https://other.sharepoint.com/sites/demo");
        assert!(verified_chain(TEAM, CHANNEL, &expected, &foreign_root, &fixed).is_err());
        let mut alias = root.clone();
        alias["remoteItem"] = json!({});
        assert!(verified_chain(TEAM, CHANNEL, &expected, &alias, &fixed).is_err());
    }
    async fn test_session() -> Session {
        Session::with_transport(
            crate::test_tab::ScriptedTab::answering(vec![]),
            crate::SessionConfig::default(),
        )
        .await
        .unwrap()
    }

    fn two_folder_request() -> (OriginalFolderRequest, Value, Value) {
        let root = folder("channelroot", "libraryroot", "General", "r1");
        let child = folder("child", "channelroot", "Projects", "c1");
        let request = OriginalFolderRequest::new(
            TEAM,
            CHANNEL,
            &[
                identity("channelroot", "libraryroot", "General", "r1"),
                identity("child", "channelroot", "Projects", "c1"),
            ],
            ROOT_WEB,
        )
        .unwrap();
        (request, root, child)
    }

    fn json_response(value: &Value) -> String {
        let body = value.to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut request = Vec::new();
        let mut buf = [0; 4096];
        loop {
            let count = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert!(count > 0);
            request.extend_from_slice(&buf[..count]);
            assert!(request.len() < 16384);
            if let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = std::str::from_utf8(&request[..header_end]).unwrap();
                let body_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                assert!(body_length <= 8192);
                if request.len() >= header_end + 4 + body_length {
                    assert_eq!(request.len(), header_end + 4 + body_length);
                    break;
                }
            }
        }
        String::from_utf8(request).unwrap()
    }

    async fn original_fixture(
        responses: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut observed = Vec::new();
            for response in responses {
                let (mut stream, _) =
                    tokio::time::timeout(Duration::from_secs(3), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                observed.push(read_http_request(&mut stream).await);
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(150), listener.accept())
                    .await
                    .is_err()
            );
            observed
        });
        (format!("http://{addr}"), task)
    }

    async fn run_original_fixture(
        request: OriginalFolderRequest,
        responses: Vec<String>,
    ) -> (Result<FolderCreateAnchor>, Vec<String>) {
        let (base, task) = original_fixture(responses).await;
        let session = test_session().await;
        let stopped = AtomicBool::new(false);
        let result = read_original_chain_from(
            &strict_content::client().unwrap(),
            &session,
            session.cache_key(),
            request,
            &stopped,
            "synthetic-token",
            preflight_deadline(),
            &base,
        )
        .await;
        (result, task.await.unwrap())
    }

    fn status_json(status: &str, value: &Value) -> String {
        let body = value.to_string();
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn step_anchor(key: (u64, u64), root: &Value) -> FolderCreateAnchor {
        let chain = verified_chain(
            TEAM,
            CHANNEL,
            &[identity("original", "channel-parent", "Documents", "v1")],
            root,
            std::slice::from_ref(root),
        )
        .unwrap();
        FolderCreateAnchor::new(key, chain, None)
    }

    fn step_before(root: &Value) -> Vec<String> {
        vec![
            json_response(root),
            json_response(root),
            status_json("404 Not Found", &json!({"error":{"code":"itemNotFound"}})),
            json_response(root),
            json_response(root),
        ]
    }

    async fn run_step_fixture(
        responses: Vec<String>,
    ) -> (
        Result<StrictCreatedFolder>,
        FolderCreateOperation,
        Vec<String>,
    ) {
        let (base, task) = original_fixture(responses).await;
        let session = test_session().await;
        let stopped = AtomicBool::new(false);
        let root = folder("original", "channel-parent", "Documents", "v1");
        let mut operation =
            FolderCreateOperation::new(step_anchor(session.cache_key(), &root)).unwrap();
        operation.prepare(&[], "Upload").unwrap();
        let result = create_folder_step_from(
            &strict_content::client().unwrap(),
            &session,
            &mut operation,
            &stopped,
            "synthetic-token",
            preflight_deadline(),
            &base,
        )
        .await;
        (result, operation, task.await.unwrap())
    }

    #[tokio::test]
    async fn strict_folder_native_step_dispatches_one_fixed_create_after_ancestry_and_confirms_exact_receipt()
     {
        let root = folder("original", "channel-parent", "Documents", "v1");
        let created = folder("created", "original", "Upload", "new1");
        let later = folder("original", "channel-parent", "Documents", "v2");
        let mut responses = step_before(&root);
        responses.extend([
            status_json("201 Created", &created),
            json_response(&created),
            json_response(&later),
            json_response(&later),
        ]);
        let (result, operation, observed) = run_step_fixture(responses).await;
        assert_eq!(result.unwrap().item_id(), "created");
        assert_eq!(
            operation.phase,
            FolderCreatePhase::Ready(OriginalRevision::Later)
        );
        assert_eq!(operation.receipts.len(), 1);
        assert_eq!(observed.len(), 9);
        let channel_path =
            format!("/v1.0/teams/{TEAM}/channels/19%3Aabc_def-123%40thread.tacv2/filesFolder");
        let fixed = "/v1.0/drives/b%21drive/items/original";
        for (index, path) in [
            (0, channel_path.as_str()),
            (1, fixed),
            (2, "/v1.0/drives/b%21drive/items/original:/Upload"),
            (3, channel_path.as_str()),
            (4, fixed),
            (6, "/v1.0/drives/b%21drive/items/created"),
            (7, channel_path.as_str()),
            (8, fixed),
        ] {
            assert!(observed[index].starts_with(&format!("GET {path} HTTP/1.1\r\n")));
        }
        let post = &observed[5];
        assert!(post.starts_with("POST /v1.0/drives/b%21drive/items/original/children?@microsoft.graph.conflictBehavior=fail HTTP/1.1\r\n"));
        let body: Value = serde_json::from_str(post.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(
            body,
            json!({"name":"Upload","folder":{},"@microsoft.graph.conflictBehavior":"fail"})
        );
        for request in &observed {
            let lower = request.to_ascii_lowercase();
            assert!(lower.contains("authorization: bearer synthetic-token\r\n"));
            assert!(lower.contains("accept-encoding: identity\r\n"));
            assert!(!lower.contains("cookie:") && !lower.contains("referer:"));
        }
        assert_eq!(
            observed
                .iter()
                .filter(|request| request.starts_with("POST "))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn strict_folder_native_step_refuses_occupied_wrong_absence_or_changed_ancestry_before_post()
     {
        let root = folder("original", "channel-parent", "Documents", "v1");
        for (name, error) in [
            (json_response(&root), StrictFolderCreateError::Conflict),
            (
                status_json("404 Not Found", &json!({"error":{"code":"accessDenied"}})),
                StrictFolderCreateError::Changed,
            ),
            (
                status_json("401 Unauthorized", &json!({})),
                StrictFolderCreateError::Unauthorized,
            ),
        ] {
            let (result, mut operation, requests) =
                run_step_fixture(vec![json_response(&root), json_response(&root), name]).await;
            assert!(matches!(result, Err(actual) if actual == error));
            assert_eq!(operation.phase, FolderCreatePhase::Terminal);
            assert_eq!(operation.stop(), error);
            assert!(requests.iter().all(|request| request.starts_with("GET ")));
        }
        let mut changed = step_before(&root);
        changed.truncate(3);
        changed.push(json_response(&folder(
            "original",
            "channel-parent",
            "Documents",
            "changed",
        )));
        let (result, operation, requests) = run_step_fixture(changed).await;
        assert!(matches!(result, Err(StrictFolderCreateError::Changed)));
        assert_eq!(operation.phase, FolderCreatePhase::Terminal);
        assert_eq!(requests.len(), 4);
        assert!(requests.iter().all(|request| request.starts_with("GET ")));
    }

    #[tokio::test]
    async fn strict_folder_native_step_never_replays_conflict_redirect_or_unverified_post() {
        let root = folder("original", "channel-parent", "Documents", "v1");
        for (response, expected) in [
            (status_json("409 Conflict", &json!({"error":{"code":"nameAlreadyExists"}})), StrictFolderCreateError::Conflict),
            (status_json("409 Conflict", &json!({"error":{"code":"other"}})), StrictFolderCreateError::Unconfirmed),
            ("HTTP/1.1 302 Found\r\nLocation: https://example.invalid/never\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), StrictFolderCreateError::Unconfirmed),
            (status_json("201 Created", &folder("created","wrong","Upload","new1")), StrictFolderCreateError::Unconfirmed),
            (status_json("500 Error", &json!({})), StrictFolderCreateError::Unconfirmed),
        ] {
            let mut responses = step_before(&root);
            responses.push(response);
            let (result, mut operation, requests) = run_step_fixture(responses).await;
            assert!(matches!(result, Err(error) if error == expected), "{expected}");
            assert_eq!(operation.phase, FolderCreatePhase::Terminal);
            assert!(operation.receipts.is_empty());
            assert_eq!(operation.stop(), expected);
            assert_eq!(operation.prepare(&[], "Upload"), Err(expected));
            assert_eq!(requests.len(), 6);
            assert_eq!(requests.iter().filter(|request| request.starts_with("POST ")).count(), 1);
        }
        // A valid 201 followed by a wrong independent GET must not produce a
        // receipt or try cleanup; no further GET or POST is sent.
        let mut responses = step_before(&root);
        responses.extend([
            status_json(
                "201 Created",
                &folder("created", "original", "Upload", "new1"),
            ),
            json_response(&folder("created", "wrong", "Upload", "new1")),
        ]);
        let (result, operation, requests) = run_step_fixture(responses).await;
        assert!(matches!(result, Err(StrictFolderCreateError::Unconfirmed)));
        assert!(operation.receipts.is_empty());
        assert_eq!(requests.len(), 7);

        let created = folder("created", "original", "Upload", "new1");
        let mut responses = step_before(&root);
        responses.extend([
            status_json("201 Created", &created),
            json_response(&created),
            json_response(&folder("original", "wrong", "Documents", "v2")),
        ]);
        let (result, operation, requests) = run_step_fixture(responses).await;
        assert!(matches!(result, Err(StrictFolderCreateError::Unconfirmed)));
        assert!(operation.receipts.is_empty());
        assert_eq!(requests.len(), 8);
    }

    #[tokio::test]
    async fn strict_folder_native_step_cancel_or_revoke_after_dispatch_is_unconfirmed_no_replay() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (partial_body, revoke) in [(false, false), (true, false), (true, true)] {
            let root = folder("original", "channel-parent", "Documents", "v1");
            let responses = step_before(&root);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                for response in responses {
                    let (mut stream, _) =
                        tokio::time::timeout(Duration::from_secs(3), listener.accept())
                            .await
                            .unwrap()
                            .unwrap();
                    assert!(read_http_request(&mut stream).await.starts_with("GET "));
                    stream.write_all(response.as_bytes()).await.unwrap();
                    stream.shutdown().await.unwrap();
                }
                let (mut stream, _) =
                    tokio::time::timeout(Duration::from_secs(3), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let request = read_http_request(&mut stream).await;
                assert!(request.starts_with("POST "));
                if partial_body {
                    stream.write_all(b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{").await.unwrap();
                }
                ready_tx.send(()).unwrap();
                let mut buf = [0; 1];
                let result = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
                    .await
                    .unwrap();
                assert!(matches!(result, Ok(0) | Err(_)));
                assert!(
                    tokio::time::timeout(Duration::from_millis(150), listener.accept())
                        .await
                        .is_err()
                );
            });
            let session = test_session().await;
            let cancelled = AtomicBool::new(false);
            let client = strict_content::client().unwrap();
            let mut operation =
                FolderCreateOperation::new(step_anchor(session.cache_key(), &root)).unwrap();
            operation.prepare(&[], "Upload").unwrap();
            let stop = async {
                tokio::time::timeout(Duration::from_secs(3), ready_rx)
                    .await
                    .unwrap()
                    .unwrap();
                if revoke {
                    session.revoke();
                } else {
                    cancelled.store(true, Ordering::Release);
                }
            };
            let (result, ()) = tokio::join!(
                create_folder_step_from(
                    &client,
                    &session,
                    &mut operation,
                    &cancelled,
                    "synthetic-token",
                    preflight_deadline(),
                    &base,
                ),
                stop,
            );
            assert!(matches!(result, Err(StrictFolderCreateError::Unconfirmed)));
            assert_eq!(operation.phase, FolderCreatePhase::Terminal);
            assert!(operation.receipts.is_empty());
            assert!(operation.prepare(&[], "Upload").is_err());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn strict_folder_native_step_dropped_future_stops_and_preserves_uncertainty() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for after_dispatch in [false, true] {
            let root = folder("original", "channel-parent", "Documents", "v1");
            let responses = if after_dispatch {
                step_before(&root)
            } else {
                Vec::new()
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                for response in responses {
                    let (mut stream, _) =
                        tokio::time::timeout(Duration::from_secs(3), listener.accept())
                            .await
                            .unwrap()
                            .unwrap();
                    assert!(read_http_request(&mut stream).await.starts_with("GET "));
                    stream.write_all(response.as_bytes()).await.unwrap();
                    stream.shutdown().await.unwrap();
                }
                let (mut stream, _) =
                    tokio::time::timeout(Duration::from_secs(3), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let request = read_http_request(&mut stream).await;
                assert!(request.starts_with(if after_dispatch { "POST " } else { "GET " }));
                ready_tx.send(()).unwrap();
                let mut buf = [0; 1];
                let result = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
                    .await
                    .unwrap();
                assert!(matches!(result, Ok(0) | Err(_)));
                assert!(
                    tokio::time::timeout(Duration::from_millis(150), listener.accept())
                        .await
                        .is_err()
                );
            });
            let session = test_session().await;
            let cancelled = AtomicBool::new(false);
            let client = strict_content::client().unwrap();
            let mut operation =
                FolderCreateOperation::new(step_anchor(session.cache_key(), &root)).unwrap();
            operation.prepare(&[], "Upload").unwrap();
            {
                let mut step = Box::pin(create_folder_step_from(
                    &client,
                    &session,
                    &mut operation,
                    &cancelled,
                    "synthetic-token",
                    preflight_deadline(),
                    &base,
                ));
                tokio::select! {
                    _ = &mut step => panic!("stalled request unexpectedly completed"),
                    ready = tokio::time::timeout(Duration::from_secs(3), ready_rx) => {
                        ready.unwrap().unwrap();
                    }
                }
                // Drop the future itself, without setting the cooperative flag.
            }
            assert_eq!(operation.phase, FolderCreatePhase::Terminal);
            assert!(operation.pending.is_none());
            assert!(operation.receipts.is_empty());
            let expected = if after_dispatch {
                StrictFolderCreateError::Unconfirmed
            } else {
                StrictFolderCreateError::Stopped
            };
            assert_eq!(operation.stop(), expected);
            assert_eq!(operation.prepare(&[], "Upload"), Err(expected));
            assert_eq!(operation.stop(), expected);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn strict_folder_preflight_reads_only_exact_channel_and_fixed_id_paths() {
        let (request, root, child) = two_folder_request();
        let (result, observed) = run_original_fixture(
            request,
            vec![
                json_response(&root),
                json_response(&root),
                json_response(&child),
            ],
        )
        .await;
        let anchor = result.unwrap();
        assert_eq!(anchor.item, "child");
        assert_eq!(anchor.drive, "b!drive");
        assert_eq!(observed.len(), 3);
        for (request, path) in observed.iter().zip([
            format!("/v1.0/teams/{TEAM}/channels/19%3Aabc_def-123%40thread.tacv2/filesFolder"),
            "/v1.0/drives/b%21drive/items/channelroot".into(),
            "/v1.0/drives/b%21drive/items/child".into(),
        ]) {
            assert!(request.starts_with(&format!("GET {path} HTTP/1.1\r\n")));
            let lower = request.to_ascii_lowercase();
            assert!(lower.contains("authorization: bearer synthetic-token\r\n"));
            assert!(lower.contains("accept-encoding: identity\r\n"));
            assert!(!lower.contains("cookie:") && !lower.contains("referer:"));
        }
    }

    #[tokio::test]
    async fn strict_folder_preflight_refuses_wrong_root_and_changed_fixed_crumb() {
        let (request, root, mut child) = two_folder_request();
        let other = folder("different", "libraryroot", "General", "r1");
        let (wrong, observed) =
            run_original_fixture(request.clone(), vec![json_response(&other)]).await;
        assert!(matches!(wrong, Err(StrictFolderCreateError::Changed)));
        assert_eq!(observed.len(), 1);
        child["parentReference"]["id"] = json!("elsewhere");
        let (moved, observed) = run_original_fixture(
            request,
            vec![
                json_response(&root),
                json_response(&root),
                json_response(&child),
            ],
        )
        .await;
        assert!(matches!(moved, Err(StrictFolderCreateError::Changed)));
        assert_eq!(observed.len(), 3);
    }

    #[tokio::test]
    async fn strict_folder_preflight_rejects_redirect_auth_compression_ranges_and_limits() {
        for (response, expected) in [
            ("HTTP/1.1 302 Found\r\nLocation: /other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), StrictFolderCreateError::Unavailable),
            ("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), StrictFolderCreateError::Unauthorized),
            ("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), StrictFolderCreateError::Denied),
            ("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), StrictFolderCreateError::Changed),
            ("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), StrictFolderCreateError::Unavailable),
            ("HTTP/1.1 200 OK\r\nContent-Range: bytes 0-1/2\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".into(), StrictFolderCreateError::Unavailable),
            (format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", MAX_METADATA_BODY + 1), StrictFolderCreateError::Limit),
            ("HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n{}".into(), StrictFolderCreateError::Unavailable),
        ] {
            let (request, _, _) = two_folder_request();
            let (result, observed) = run_original_fixture(request, vec![response]).await;
            assert!(matches!(result, Err(error) if error == expected), "{expected}");
            assert_eq!(observed.len(), 1);
        }
    }

    #[tokio::test]
    async fn strict_folder_preflight_aggregate_budget_stops_before_next_body() {
        let mut expected = Vec::new();
        let mut response = Vec::new();
        let mut previous = "libraryroot".to_owned();
        for index in 0..5 {
            let id = format!("node{index}");
            let name = format!("Folder{index}");
            let mut raw = folder(&id, &previous, &name, "v1");
            raw["padding"] = json!("x".repeat(MAX_METADATA_BODY - 700));
            expected.push(identity(&id, &previous, &name, "v1"));
            if index == 0 {
                response.push(json_response(&raw));
            }
            response.push(json_response(&raw));
            previous = id;
        }
        // Root first plus three fixed IDs fit just under four MiB. The
        // fifth body is refused by the aggregate budget; no sixth GET.
        response.truncate(5);
        let request = OriginalFolderRequest::new(TEAM, CHANNEL, &expected, ROOT_WEB).unwrap();
        let (result, observed) = run_original_fixture(request, response).await;
        assert!(matches!(result, Err(StrictFolderCreateError::Limit)));
        assert_eq!(observed.len(), 5);
    }

    #[tokio::test]
    async fn strict_folder_preflight_cancels_stalled_headers_and_body() {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (partial_body, revoke) in [(false, false), (true, false), (true, true)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut stream, _) =
                    tokio::time::timeout(Duration::from_secs(3), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                read_http_request(&mut stream).await;
                if partial_body {
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{")
                        .await
                        .unwrap();
                }
                ready_tx.send(()).unwrap();
                let mut buf = [0; 1];
                let result = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
                    .await
                    .unwrap();
                assert!(matches!(result, Ok(0) | Err(_)));
            });
            let session = test_session().await;
            let (request, _, _) = two_folder_request();
            let cancelled = AtomicBool::new(false);
            let client = strict_content::client().unwrap();
            let stop = async {
                tokio::time::timeout(Duration::from_secs(3), ready_rx)
                    .await
                    .unwrap()
                    .unwrap();
                if revoke {
                    session.revoke();
                } else {
                    cancelled.store(true, Ordering::Release);
                }
            };
            let (result, ()) = tokio::join!(
                read_original_chain_from(
                    &client,
                    &session,
                    session.cache_key(),
                    request,
                    &cancelled,
                    "synthetic-token",
                    preflight_deadline(),
                    &base
                ),
                stop,
            );
            assert!(matches!(result, Err(StrictFolderCreateError::Stopped)));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn strict_folder_preflight_refuses_page_stale_and_exhausted_deadline_before_dispatch() {
        let session = test_session().await;
        let (request, _, _) = two_folder_request();
        let cancelled = AtomicBool::new(false);
        let page = session
            .preflight_original_folder_once(session.cache_key(), request.clone(), &cancelled)
            .await;
        assert!(matches!(page, Err(StrictFolderCreateError::Unsupported)));
        let stale_key = (session.cache_key().0, session.cache_key().1 + 1);
        let stale = session
            .preflight_original_folder_once(stale_key, request, &cancelled)
            .await;
        assert!(matches!(stale, Err(StrictFolderCreateError::Stopped)));
        let expired: Result<()> = bounded(
            &session,
            session.cache_key(),
            &cancelled,
            Instant::now(),
            async { panic!("expired work must not start") },
        )
        .await;
        assert_eq!(expired, Err(StrictFolderCreateError::Limit));
    }
}
