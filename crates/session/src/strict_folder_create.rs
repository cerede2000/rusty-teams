//! Pure validation for a future native Graph create-only folder transport.
//!
//! No transport, UI, or cloud write is invoked here. Before use, a separate
//! native core path must prove the original channel's filesFolder and all
//! visible ordinary folder crumbs (no linked-library alias), freeze that
//! exact anchor/session before consent, then reobserve every ancestor under
//! the one-shot write lane. Only a fixed Graph POST and independent GET can
//! produce the creation receipt. No caller-supplied request URL or headers.

use crate::{strict_content::path_id, trusted_url::library_sharepoint_url};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    fmt::Write as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_normalization::UnicodeNormalization;

const MAX_ANCESTORS: usize = 16;
const MAX_USED_IDS: usize = 500;
const MAX_ORIGINAL_CRUMBS: usize = 16;
// Conservative decoded server-relative path (including site, library,
// folder and filename) budget. Counting UTF-16 units is deliberately no
// looser than the documented 400-character service limit.
const MAX_SERVER_PATH: usize = 400;
const MAX_REMOTE_CALLS: usize = 4_000;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TREE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RELATIVE_UTF16: usize = 300;
const MAX_RELATIVE_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum StrictFolderCreateError {
    #[error("invalid folder creation request")]
    InvalidInput,
    #[error("original library folder changed or could not be verified")]
    Changed,
    #[error("a folder or file with the same name already exists")]
    Conflict,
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

fn upload_name_key(name: &str, directory: bool, selected_root: bool) -> Option<String> {
    if !component_ok(name) {
        return None;
    }
    let normalized: String = name.nfkc().collect();
    if !component_ok(&normalized) {
        return None;
    }
    let key: String = normalized
        .chars()
        .flat_map(char::to_uppercase)
        .nfkc()
        .collect();
    if !component_ok(&key) {
        return None;
    }
    let stem = key.split('.').next().unwrap_or("").trim_end();
    let valid = !name.starts_with('.')
        && !key.starts_with('.')
        && !key.starts_with("~$")
        && !key.contains("_VTI_")
        && key != "DESKTOP.INI"
        && !matches!(stem, "COM0" | "LPT0")
        && !key.contains(['#', '%'])
        && !(selected_root && key == "FORMS")
        && !(directory && name.starts_with(['゛', 'ဧ']));
    valid.then_some(key)
}

fn new_name(name: &str, selected_root: bool) -> bool {
    upload_name_key(name, true, selected_root).is_some()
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

fn web_location(web: &str) -> Result<(String, String)> {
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
    if raw_path != url.path() {
        return Err(StrictFolderCreateError::Changed);
    }
    if raw_path.starts_with("//") || raw_path.ends_with("//") {
        return Err(StrictFolderCreateError::Changed);
    }
    let path = raw_path.trim_start_matches('/').trim_end_matches('/');
    let mut decoded_path = String::new();
    if !path.is_empty() {
        for (index, segment) in path.split('/').enumerate() {
            let segment = decode_web_segment(segment).ok_or(StrictFolderCreateError::Changed)?;
            if index == 0 && segment.eq_ignore_ascii_case("personal") {
                return Err(StrictFolderCreateError::Changed);
            }
            decoded_path.push('/');
            decoded_path.push_str(&segment);
        }
    } else {
        decoded_path.push('/');
    }
    if decoded_path.encode_utf16().count() > MAX_SERVER_PATH {
        return Err(StrictFolderCreateError::Changed);
    }
    Ok((host.into(), decoded_path))
}

fn origin(web: &str) -> Result<String> {
    web_location(web).map(|(host, _)| host)
}

fn server_path(raw: &Value) -> Result<String> {
    web_location(text(raw, "webUrl")?).map(|(_, path)| path)
}

fn child_server_path(parent: &str, name: &str) -> Result<String> {
    let path = format!("{}/{}", parent.trim_end_matches('/'), name);
    if path.encode_utf16().count() > MAX_SERVER_PATH {
        return Err(StrictFolderCreateError::InvalidInput);
    }
    Ok(path)
}

fn valid_origin_host(host: &str) -> bool {
    host.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        && origin(&format!("https://{host}/")).is_ok_and(|actual| actual == host)
}

// The ordinary channel library view can contain linked libraries. A
// destination selection must describe the full visible chain, beginning
// at the expected channel filesFolder. It cannot authorize itself merely
// by supplying the last drive/item pair.
#[derive(Clone)]
struct OriginalCrumb {
    drive: String,
    item: String,
    name: String,
}
#[derive(Clone)]
struct OriginalFolderRequest {
    team: String,
    channel: String,
    crumbs: Vec<OriginalCrumb>,
}
impl OriginalFolderRequest {
    fn new(team: &str, channel: &str, crumbs: Vec<OriginalCrumb>) -> Result<Self> {
        if !team_id(team)
            || !channel_id(channel)
            || crumbs.is_empty()
            || crumbs.len() > MAX_ORIGINAL_CRUMBS
        {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        let drive = &crumbs[0].drive;
        let mut ids = HashSet::new();
        if crumbs.iter().any(|crumb| {
            !path_id(&crumb.drive)
                || crumb.drive != *drive
                || !path_id(&crumb.item)
                || !ids.insert(crumb.item.as_str())
                || !safe_name(&crumb.name)
        }) {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        Ok(Self {
            team: team.into(),
            channel: channel.into(),
            crumbs,
        })
    }
    fn channel_path(&self) -> String {
        format!(
            "/v1.0/teams/{}/channels/{}/filesFolder",
            encode(&self.team),
            encode(&self.channel)
        )
    }
    fn item_paths(&self) -> impl Iterator<Item = String> + '_ {
        self.crumbs.iter().map(|crumb| {
            format!(
                "/v1.0/drives/{}/items/{}",
                encode(&crumb.drive),
                encode(&crumb.item)
            )
        })
    }
}
fn team_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
fn channel_id(id: &str) -> bool {
    id.len() <= 512
        && id
            .strip_prefix("19:")
            .and_then(|s| {
                s.strip_suffix("@thread.tacv2")
                    .or_else(|| s.strip_suffix("@thread.skype"))
            })
            .is_some_and(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
}

// Immutable identity of the complete original channel chain. The raw
// filesFolder result and fixed independent Graph reads are inputs produced
// only by the eventual strict native transport, never by UI/demo callers.
#[derive(Clone)]
struct VerifiedOriginalFolder {
    request: OriginalFolderRequest,
    root_parent: String,
    origin_host: String,
    paths: Vec<String>,
}
impl VerifiedOriginalFolder {
    fn from_reads(
        request: &OriginalFolderRequest,
        channel_root: &Value,
        items: &[Value],
    ) -> Result<Self> {
        let root = &request.crumbs[0];
        let root_parent = channel_root
            .pointer("/parentReference/id")
            .and_then(Value::as_str)
            .filter(|id| path_id(id) && !request.crumbs.iter().any(|crumb| crumb.item == *id))
            .ok_or(StrictFolderCreateError::Changed)?;
        let origin_host = origin(text(channel_root, "webUrl")?)?;
        let paths = items.iter().map(server_path).collect::<Result<Vec<_>>>()?;
        let verified = Self {
            request: request.clone(),
            root_parent: root_parent.into(),
            origin_host,
            paths,
        };
        // Check the channel route and the independent item route. A path
        // returned by filesFolder that aliases some other object is refused.
        verified.reobserve(channel_root, items)?;
        let raw = items.first().ok_or(StrictFolderCreateError::Changed)?;
        if text(raw, "eTag")? != text(channel_root, "eTag")? || text(raw, "id")? != root.item {
            return Err(StrictFolderCreateError::Changed);
        }
        Ok(verified)
    }
    fn reobserve(&self, channel_root: &Value, items: &[Value]) -> Result<()> {
        let crumbs = &self.request.crumbs;
        if items.len() != crumbs.len() {
            return Err(StrictFolderCreateError::Changed);
        }
        let first = &crumbs[0];
        exact_folder(
            channel_root,
            &first.drive,
            &first.item,
            &self.root_parent,
            &first.name,
            &self.origin_host,
        )?;
        let first_raw = items.first().ok_or(StrictFolderCreateError::Changed)?;
        if text(channel_root, "eTag")? != text(first_raw, "eTag")?
            || self
                .paths
                .first()
                .is_none_or(|path| server_path(channel_root).as_ref() != Ok(path))
            || self.paths.len() != crumbs.len()
        {
            return Err(StrictFolderCreateError::Changed);
        }
        let mut parent = self.root_parent.as_str();
        for (index, (crumb, raw)) in crumbs.iter().zip(items).enumerate() {
            exact_folder(
                raw,
                &crumb.drive,
                &crumb.item,
                parent,
                &crumb.name,
                &self.origin_host,
            )?;
            let observed = server_path(raw)?;
            if observed != self.paths[index]
                || observed.rsplit('/').next() != Some(crumb.name.as_str())
                || (index > 0
                    && child_server_path(&self.paths[index - 1], &crumb.name).as_ref()
                        != Ok(&observed))
            {
                return Err(StrictFolderCreateError::Changed);
            }
            parent = &crumb.item;
        }
        Ok(())
    }
    fn destination_path(&self) -> &str {
        self.paths.last().expect("verified nonempty original path")
    }
    fn destination(&self) -> (&OriginalCrumb, &str) {
        let crumbs = &self.request.crumbs;
        let last = crumbs.last().expect("nonempty verified crumbs");
        let parent = if crumbs.len() == 1 {
            self.root_parent.as_str()
        } else {
            crumbs[crumbs.len() - 2].item.as_str()
        };
        (last, parent)
    }
    fn contains_id(&self, id: &str) -> bool {
        self.root_parent == id || self.request.crumbs.iter().any(|crumb| crumb.item == id)
    }
}

#[derive(Clone)]
pub struct FolderCreateAnchor {
    operation: Arc<()>,
    admitted: Arc<AtomicBool>,
    original: VerifiedOriginalFolder,
    key: (u64, u64),
    drive: String,
    item: String,
    parent: String,
    name: String,
    initial_e_tag: String,
    origin_host: String,
}
impl FolderCreateAnchor {
    /// This projector is private to the native implementation. It does
    /// not substitute for the actual strict Graph request/response proof.
    fn from_reads(
        key: (u64, u64),
        request: &OriginalFolderRequest,
        channel_root: &Value,
        items: &[Value],
    ) -> Result<Self> {
        let original = VerifiedOriginalFolder::from_reads(request, channel_root, items)?;
        let (destination, parent) = original.destination();
        let initial_e_tag = text(
            items.last().ok_or(StrictFolderCreateError::Changed)?,
            "eTag",
        )?
        .to_owned();
        Ok(Self {
            operation: Arc::new(()),
            admitted: Arc::new(AtomicBool::new(false)),
            key,
            drive: destination.drive.clone(),
            item: destination.item.clone(),
            parent: parent.into(),
            name: destination.name.clone(),
            initial_e_tag,
            origin_host: original.origin_host.clone(),
            original,
        })
    }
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
    server_path: String,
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
    first_create: bool,
    name: String,
    expected_path: String,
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
            if !path_id(id) || anchor.original.contains_id(id) || !used.insert(id.clone()) {
                return Err(StrictFolderCreateError::InvalidInput);
            }
        }
        let mut previous = anchor.item.as_str();
        let mut previous_path = anchor.original.destination_path();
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
                || child_server_path(previous_path, &folder.name).as_ref()
                    != Ok(&folder.server_path)
            {
                return Err(StrictFolderCreateError::InvalidInput);
            }
            previous = &folder.item;
            previous_path = &folder.server_path;
        }
        let expected_path = child_server_path(previous_path, name)?;
        let first_create = used.is_empty();
        used.insert(anchor.original.root_parent.clone());
        used.extend(
            anchor
                .original
                .request
                .crumbs
                .iter()
                .map(|crumb| crumb.item.clone()),
        );
        Ok(Self {
            anchor: anchor.clone(),
            ancestors: ancestors.to_vec(),
            used,
            first_create,
            name: name.into(),
            expected_path,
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

// A preflight for the complete staged local tree, including files, is
// required before the first POST. This is purely metadata and cannot stage
// bytes or authorize remote writes. The native operation must retain the
// exact plan and enforce its real request/deadline limits as it runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PlannedKind {
    Folder,
    File { size: u64 },
}
#[derive(Clone)]
struct PlannedNode {
    components: Vec<String>,
    kind: PlannedKind,
}
struct PreparedTree {
    nodes: Vec<PlannedNode>,
    max_calls: usize,
    // Same exact operation anchor; a plan from another preflight/session
    // must not be used to bypass its full destination-path budget.
    operation: Arc<()>,
}
impl PreparedTree {
    fn new(anchor: &FolderCreateAnchor, nodes: Vec<PlannedNode>) -> Result<Self> {
        if nodes.is_empty() || nodes.len() > MAX_USED_IDS {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        let mut paths: HashMap<Vec<String>, PlannedKind> = HashMap::new();
        let mut keys = HashSet::new();
        let mut root: Option<&str> = None;
        let mut bytes = 0u64;
        // Initial channel/filesFolder and exact original item reads.
        let mut calls = 1 + anchor.original.request.crumbs.len();
        for node in &nodes {
            let path = &node.components;
            if path.is_empty() || path.len() > MAX_ANCESTORS {
                return Err(StrictFolderCreateError::InvalidInput);
            }
            let directory = node.kind == PlannedKind::Folder;
            let name = path.last().expect("nonempty path");
            if path.len() == 1 {
                if root.is_some() || !directory {
                    return Err(StrictFolderCreateError::InvalidInput);
                }
                root = Some(name);
            } else if root != Some(path[0].as_str())
                || paths.get(&path[..path.len() - 1]) != Some(&PlannedKind::Folder)
            {
                return Err(StrictFolderCreateError::InvalidInput);
            }
            let mut relative_units = path.len() - 1;
            let mut relative_bytes = path.len() - 1;
            let mut key = Vec::with_capacity(path.len());
            let mut remote_path = anchor.original.destination_path().to_owned();
            for (index, component) in path.iter().enumerate() {
                let key_part =
                    upload_name_key(component, index + 1 < path.len() || directory, index == 0)
                        .ok_or(StrictFolderCreateError::InvalidInput)?;
                key.push(key_part);
                relative_units = relative_units
                    .checked_add(component.encode_utf16().count())
                    .ok_or(StrictFolderCreateError::InvalidInput)?;
                relative_bytes = relative_bytes
                    .checked_add(component.len())
                    .ok_or(StrictFolderCreateError::InvalidInput)?;
                remote_path = child_server_path(&remote_path, component)?;
            }
            if relative_units > MAX_RELATIVE_UTF16
                || relative_bytes > MAX_RELATIVE_BYTES
                || !keys.insert(key)
                || paths.insert(path.clone(), node.kind).is_some()
            {
                return Err(StrictFolderCreateError::InvalidInput);
            }
            // Conservatively budget three full chain observations (prior
            // to name probe, immediately before dispatch, and afterward),
            // plus name probe, POST and independent new item GET. For file
            // entries reserve an additional bounded 64 calls for upload
            // session, fragments and verification; future file transport
            // must enforce this and actual calls, not treat it as a grant.
            let chain = 1 + anchor.original.request.crumbs.len() + path.len() - 1;
            let mut step_calls = 3 * chain + 3;
            if let PlannedKind::File { size } = node.kind {
                if size == 0 || size > MAX_FILE_BYTES {
                    return Err(StrictFolderCreateError::InvalidInput);
                }
                bytes = bytes
                    .checked_add(size)
                    .filter(|n| *n <= MAX_TREE_BYTES)
                    .ok_or(StrictFolderCreateError::InvalidInput)?;
                step_calls += 64;
            }
            calls = calls
                .checked_add(step_calls)
                .filter(|n| *n <= MAX_REMOTE_CALLS)
                .ok_or(StrictFolderCreateError::InvalidInput)?;
        }
        Ok(Self {
            nodes,
            max_calls: calls,
            operation: Arc::clone(&anchor.operation),
        })
    }
}

// Pure internal sequencing for the directory-only part of a future upload.
// No caller supplies used IDs or creation receipts as ancestors. Full file
// transport is not yet implemented and trees containing files cannot start
// this sequence. A later integrated sequence must implement file steps
// rather than dispatching a partial directory-only feature into a tenant.
struct DirectorySequence {
    anchor: FolderCreateAnchor,
    plan: PreparedTree,
    next: usize,
    active: Option<StrictFolderCreateTarget>,
    confirmed: HashMap<Vec<String>, StrictCreatedFolder>,
    stopped: bool,
}
impl DirectorySequence {
    fn new(anchor: FolderCreateAnchor, plan: PreparedTree) -> Result<Self> {
        if !Arc::ptr_eq(&anchor.operation, &plan.operation)
            || plan.nodes.iter().any(|n| n.kind != PlannedKind::Folder)
        {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        if anchor
            .admitted
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        Ok(Self {
            anchor,
            plan,
            next: 0,
            active: None,
            confirmed: HashMap::new(),
            stopped: false,
        })
    }
    fn begin_next(&mut self) -> Result<Option<&StrictFolderCreateTarget>> {
        if self.stopped {
            return Err(StrictFolderCreateError::Stopped);
        }
        if self.active.is_some() {
            self.active = None;
            self.stopped = true;
            return Err(StrictFolderCreateError::Unconfirmed);
        }
        let Some(node) = self.plan.nodes.get(self.next) else {
            return Ok(None);
        };
        let mut ancestors = Vec::new();
        for depth in 1..node.components.len() {
            let Some(receipt) = self.confirmed.get(&node.components[..depth]) else {
                self.stopped = true;
                return Err(StrictFolderCreateError::InvalidInput);
            };
            ancestors.push(receipt.clone());
        }
        let used = self
            .confirmed
            .values()
            .map(|receipt| receipt.item.clone())
            .collect::<Vec<_>>();
        let name = node.components.last().expect("validated nonempty path");
        match StrictFolderCreateTarget::new(&self.anchor, &ancestors, &used, name) {
            Ok(target) => {
                self.active = Some(target);
                Ok(self.active.as_ref())
            }
            Err(error) => {
                self.stopped = true;
                Err(error)
            }
        }
    }
    // Called only with the verified receipt from the actual one-shot
    // native create+post-chain operation. Any ambiguity stops the whole
    // plan without changing prior confirmed entries or enabling replay.
    fn finish(&mut self, result: Result<StrictCreatedFolder>) -> Result<()> {
        if self.stopped {
            return Err(StrictFolderCreateError::Stopped);
        }
        let Some(target) = self.active.take() else {
            self.stopped = true;
            return Err(StrictFolderCreateError::InvalidInput);
        };
        let receipt = match result {
            Ok(receipt) => receipt,
            Err(error) => {
                self.stopped = true;
                return Err(error);
            }
        };
        if !Arc::ptr_eq(&target.anchor.operation, &receipt.operation)
            || target.anchor.key != receipt.key
            || receipt.drive != target.anchor.drive
            || receipt.origin_host != target.anchor.origin_host
            || receipt.parent != target.current_parent()
            || receipt.name != target.name
            || receipt.server_path != target.expected_path
            || target.used.contains(&receipt.item)
            || !path_id(&receipt.item)
            || !valid_tag(&receipt.e_tag)
        {
            self.stopped = true;
            return Err(StrictFolderCreateError::Unconfirmed);
        }
        let path = self.plan.nodes[self.next].components.clone();
        if self.confirmed.insert(path, receipt).is_some() {
            self.stopped = true;
            return Err(StrictFolderCreateError::Unconfirmed);
        }
        self.next += 1;
        Ok(())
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

fn verify_ancestry(
    target: &StrictFolderCreateTarget,
    root: &Value,
    ancestors: &[Value],
    before_dispatch: bool,
) -> Result<()> {
    let anchor = &target.anchor;
    exact_folder(
        root,
        &anchor.drive,
        &anchor.item,
        &anchor.parent,
        &anchor.name,
        &anchor.origin_host,
    )?;
    if server_path(root)? != anchor.original.destination_path() {
        return Err(StrictFolderCreateError::Changed);
    }
    // Our own child creates can change directory eTags; initial anchor
    // revision is mandatory only for the first create before dispatch.
    if before_dispatch && target.first_create && text(root, "eTag")? != anchor.initial_e_tag {
        return Err(StrictFolderCreateError::Changed);
    }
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
        if server_path(raw)? != expected.server_path {
            return Err(StrictFolderCreateError::Changed);
        }
    }
    Ok(())
}

// Both pre- and post-dispatch operations must supply the fixed channel
// route and each independent raw item observation, in original order.
fn verify_full_ancestry(
    target: &StrictFolderCreateTarget,
    channel_root: &Value,
    original_items: &[Value],
    created_ancestors: &[Value],
    before_dispatch: bool,
) -> Result<()> {
    target
        .anchor
        .original
        .reobserve(channel_root, original_items)?;
    verify_ancestry(
        target,
        original_items
            .last()
            .ok_or(StrictFolderCreateError::Changed)?,
        created_ancestors,
        before_dispatch,
    )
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
fn verify_creation(
    target: &StrictFolderCreateTarget,
    post: &Value,
    fresh: &Value,
) -> Result<StrictCreatedFolder> {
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
            && !value.as_str().is_some_and(|web| {
                web_location(web).is_ok_and(|(host, path)| {
                    host == target.anchor.origin_host && path == target.expected_path
                })
            })
    }) {
        return Err(invalid());
    }
    exact_folder(
        fresh,
        &target.anchor.drive,
        item,
        target.current_parent(),
        &target.name,
        &target.anchor.origin_host,
    )
    .map_err(|_| invalid())?;
    if server_path(fresh).as_ref() != Ok(&target.expected_path)
        || fresh.get("eTag").and_then(Value::as_str) != Some(tag)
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
        server_path: target.expected_path.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const TEAM: &str = "12345678-1234-1234-1234-123456789abc";
    const CHANNEL: &str = "19:example_id@thread.tacv2";
    fn crumb(item: &str, name: &str) -> OriginalCrumb {
        OriginalCrumb {
            drive: "b!drive".into(),
            item: item.into(),
            name: name.into(),
        }
    }
    fn anchor() -> FolderCreateAnchor {
        let request =
            OriginalFolderRequest::new(TEAM, CHANNEL, vec![crumb("original", "Documents")])
                .unwrap();
        let root = folder("original", "channel-parent", "Documents", "v1");
        FolderCreateAnchor::from_reads((1, 2), &request, &root, &[root.clone()]).unwrap()
    }
    fn folder(id: &str, parent: &str, name: &str, tag: &str) -> Value {
        let prefix = match parent {
            "channel-parent" | "parent" => "/sites/demo",
            "original" => "/sites/demo/Documents",
            "deep" => "/sites/demo/Documents/Subfolder",
            "generated" => "/sites/demo/Documents/New%20folder",
            _ => "/sites/demo/Foreign",
        };
        let web = format!("https://contoso.sharepoint.com{prefix}/{}", encode(name));
        json!({"id":id,"name":name,"eTag":tag,"folder":{"childCount":0},"parentReference":{"driveId":"b!drive","id":parent},
            "webUrl":web})
    }
    fn target() -> StrictFolderCreateTarget {
        StrictFolderCreateTarget::new(&anchor(), &[], &[], "New folder").unwrap()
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
        let request =
            OriginalFolderRequest::new(TEAM, CHANNEL, vec![crumb("original", "Documents")])
                .unwrap();
        let mut root = folder("original", "original", "Documents", "v1");
        assert!(FolderCreateAnchor::from_reads((1, 2), &request, &root, &[root.clone()]).is_err());
        root = folder("original", "parent", "Documents", "v1");
        root["webUrl"] = json!("https://contoso-my.sharepoint.com/sites/demo/Documents");
        assert!(FolderCreateAnchor::from_reads((1, 2), &request, &root, &[root.clone()]).is_err());
    }

    #[test]
    fn strict_folder_create_requires_exact_ordinary_ancestry_and_fresh_initial_tag() {
        let target = target();
        let root = folder("original", "channel-parent", "Documents", "v1");
        assert_eq!(verify_ancestry(&target, &root, &[], true), Ok(()));
        let changed = folder("original", "channel-parent", "Documents", "v2");
        assert_eq!(
            verify_ancestry(&target, &changed, &[], true),
            Err(StrictFolderCreateError::Changed)
        );
        assert_eq!(verify_ancestry(&target, &changed, &[], false), Ok(()));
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
        assert_eq!(verify_ancestry(&sibling, &changed, &[], true), Ok(()));
        for unsafe_path in [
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
            verify_ancestry(
                &child,
                &changed,
                &[folder("generated", "original", "New folder", "v4")],
                true
            ),
            Ok(())
        );
        let moved = folder("generated", "foreign", "New folder", "v4");
        assert_eq!(
            verify_ancestry(&child, &changed, &[moved], true),
            Err(StrictFolderCreateError::Changed)
        );
        let mut foreign = folder("generated", "original", "New folder", "v4");
        foreign["webUrl"] = json!("https://other.sharepoint.com/sites/demo/Shared%20Documents");
        assert_eq!(
            verify_ancestry(&child, &changed, &[foreign], true),
            Err(StrictFolderCreateError::Changed)
        );
    }

    #[test]
    fn strict_folder_create_proves_channel_and_entire_original_crumb_chain() {
        let request = OriginalFolderRequest::new(
            TEAM,
            CHANNEL,
            vec![crumb("original", "Documents"), crumb("deep", "Subfolder")],
        )
        .unwrap();
        assert_eq!(
            request.channel_path(),
            "/v1.0/teams/12345678-1234-1234-1234-123456789abc/channels/19%3Aexample_id%40thread.tacv2/filesFolder"
        );
        assert_eq!(
            request.item_paths().collect::<Vec<_>>(),
            [
                "/v1.0/drives/b%21drive/items/original",
                "/v1.0/drives/b%21drive/items/deep"
            ]
        );
        let root = folder("original", "channel-parent", "Documents", "v1");
        let deep = folder("deep", "original", "Subfolder", "v2");
        let items = [root.clone(), deep.clone()];
        let anchor = FolderCreateAnchor::from_reads((1, 2), &request, &root, &items).unwrap();
        let target = StrictFolderCreateTarget::new(&anchor, &[], &[], "Upload").unwrap();
        assert_eq!(target.current_parent(), "deep");
        assert_eq!(
            verify_full_ancestry(&target, &root, &items, &[], true),
            Ok(())
        );
        assert!(
            StrictFolderCreateTarget::new(&anchor, &[], &["original".into()], "Upload").is_err()
        );
        let mut changed = deep.clone();
        changed["parentReference"]["id"] = json!("other");
        assert_eq!(
            verify_full_ancestry(&target, &root, &[root.clone(), changed], &[], true),
            Err(StrictFolderCreateError::Changed)
        );
        let mut alias = root.clone();
        alias["remoteItem"] = json!({"id":"original"});
        assert!(FolderCreateAnchor::from_reads((1, 2), &request, &alias, &items).is_err());
        let mut moved = root.clone();
        moved["parentReference"]["id"] = json!("other");
        assert!(
            verify_full_ancestry(&target, &moved, &[moved.clone(), deep.clone()], &[], false)
                .is_err()
        );
        let mut cross = crumb("deep", "Subfolder");
        cross.drive = "other".into();
        assert!(
            OriginalFolderRequest::new(TEAM, CHANNEL, vec![crumb("original", "Documents"), cross])
                .is_err()
        );
        assert!(
            OriginalFolderRequest::new(
                TEAM,
                "19:bad%2f@thread.tacv2",
                vec![crumb("original", "Documents")]
            )
            .is_err()
        );
        let reused = folder("original", "deep", "Upload", "created");
        assert_eq!(
            verify_creation(&target, &reused, &reused).unwrap_err(),
            StrictFolderCreateError::Unconfirmed
        );
        let mut renamed = root.clone();
        renamed["name"] = json!("Renamed");
        assert!(
            verify_full_ancestry(&target, &renamed, &[renamed.clone(), deep], &[], false).is_err()
        );
    }

    #[test]
    fn strict_folder_create_full_decoded_destination_path_before_writes() {
        let request =
            OriginalFolderRequest::new(TEAM, CHANNEL, vec![crumb("original", "Documents")])
                .unwrap();
        let mut root = folder("original", "channel-parent", "Documents", "v1");
        // Site + encoded spaces/accents + library contribute to the decoded
        // server-relative prefix, not to the percent-encoded transport size.
        let site = format!("{}éx", "é ".repeat(69));
        let prefix = format!("/sites/{site}/Documents");
        let web = format!(
            "https://contoso.sharepoint.com/sites/{}/Documents",
            encode(&site)
        );
        root["webUrl"] = json!(web);
        let anchor =
            FolderCreateAnchor::from_reads((1, 2), &request, &root, &[root.clone()]).unwrap();
        assert_eq!(anchor.original.destination_path(), prefix);
        let root_component = "Upload";
        let parent_len = prefix.encode_utf16().count() + 1 + root_component.len();
        let file_name = "a".repeat(400 - parent_len - 1);
        assert!(file_name.len() <= 255);
        let nodes = vec![
            PlannedNode {
                components: vec![root_component.into()],
                kind: PlannedKind::Folder,
            },
            PlannedNode {
                components: vec![root_component.into(), file_name.clone()],
                kind: PlannedKind::File { size: 1 },
            },
        ];
        let exact = PreparedTree::new(&anchor, nodes.clone()).unwrap();
        assert!(exact.max_calls < MAX_REMOTE_CALLS);
        let mut excessive = nodes.clone();
        excessive[1].components[1].push('a');
        assert!(PreparedTree::new(&anchor, excessive).is_err());
        assert_eq!(
            child_server_path(
                &child_server_path(&prefix, root_component).unwrap(),
                &file_name
            )
            .unwrap()
            .encode_utf16()
            .count(),
            400
        );
        assert!(
            DirectorySequence::new(anchor, exact).is_err(),
            "no partial directory-only activation for a mixed plan"
        );
    }

    #[test]
    fn strict_folder_create_sequence_owns_plan_and_never_adopts_old_folder() {
        let anchor = anchor();
        let nodes = vec![
            PlannedNode {
                components: vec!["New folder".into()],
                kind: PlannedKind::Folder,
            },
            PlannedNode {
                components: vec!["New folder".into(), "Child".into()],
                kind: PlannedKind::Folder,
            },
            PlannedNode {
                components: vec!["New folder".into(), "Sibling".into()],
                kind: PlannedKind::Folder,
            },
        ];
        let plan = PreparedTree::new(&anchor, nodes.clone()).unwrap();
        let other_anchor = super::tests::anchor();
        assert!(DirectorySequence::new(other_anchor, plan).is_err());
        let plan = PreparedTree::new(&anchor, nodes.clone()).unwrap();
        let mut sequence = DirectorySequence::new(anchor.clone(), plan).unwrap();
        let target = sequence.begin_next().unwrap().unwrap();
        let root = folder("generated", "original", "New folder", "created");
        let receipt = verify_creation(target, &root, &root).unwrap();
        sequence.finish(Ok(receipt.clone())).unwrap();
        let child = sequence.begin_next().unwrap().unwrap();
        assert_eq!(child.current_parent(), "generated");
        assert_eq!(child.name, "Child");
        let body = folder("child", "generated", "Child", "created");
        let child_receipt = verify_creation(child, &body, &body).unwrap();
        sequence.finish(Ok(child_receipt)).unwrap();
        let sibling = sequence.begin_next().unwrap().unwrap();
        assert_eq!(sibling.name, "Sibling");
        assert!(sibling.used.contains("child"));
        assert!(sequence.finish(Ok(receipt)).is_err());
        assert!(sequence.begin_next().is_err());
        assert_eq!(sequence.confirmed.len(), 2);
        assert!(
            DirectorySequence::new(
                anchor.clone(),
                PreparedTree::new(&anchor, nodes.clone()).unwrap()
            )
            .is_err()
        );
        let next_anchor = super::tests::anchor();
        let mut double = DirectorySequence::new(
            next_anchor.clone(),
            PreparedTree::new(&next_anchor, nodes).unwrap(),
        )
        .unwrap();
        assert!(double.begin_next().unwrap().is_some());
        assert_eq!(
            double.begin_next().unwrap_err(),
            StrictFolderCreateError::Unconfirmed
        );
        assert!(double.begin_next().is_err());
    }

    #[test]
    fn strict_folder_create_plan_rejects_alias_parent_and_request_budget() {
        let anchor = anchor();
        let root = PlannedNode {
            components: vec!["Upload".into()],
            kind: PlannedKind::Folder,
        };
        let node = |name: &str| PlannedNode {
            components: vec!["Upload".into(), name.into()],
            kind: PlannedKind::Folder,
        };
        assert!(
            PreparedTree::new(&anchor, vec![root.clone(), node("abc"), node("ＡＢＣ")]).is_err()
        );
        assert!(PreparedTree::new(&anchor, vec![node("without-parent"), root.clone()]).is_err());
        let mut nodes = vec![root];
        for i in 0..499 {
            nodes.push(node(&format!("Folder {i}")));
        }
        assert!(
            PreparedTree::new(&anchor, nodes).is_err(),
            "reject excessive calls before any dispatch"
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
}
