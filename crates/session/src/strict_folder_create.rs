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
use std::{collections::HashSet, fmt, fmt::Write as _, sync::Arc};
use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_normalization::UnicodeNormalization;

const MAX_ANCESTORS: usize = 16;
const MAX_USED_IDS: usize = 500;
const MAX_ORIGINAL_CRUMBS: usize = 16;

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
    if raw_path != url.path() {
        return Err(StrictFolderCreateError::Changed);
    }
    if raw_path.starts_with("//") || raw_path.ends_with("//") {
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
        let verified = Self {
            request: request.clone(),
            root_parent: root_parent.into(),
            origin_host,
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
        let mut parent = self.root_parent.as_str();
        for (crumb, raw) in crumbs.iter().zip(items) {
            exact_folder(
                raw,
                &crumb.drive,
                &crumb.item,
                parent,
                &crumb.name,
                &self.origin_host,
            )?;
            parent = &crumb.item;
        }
        Ok(())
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
            && !value
                .as_str()
                .is_some_and(|web| origin(web).is_ok_and(|host| host == target.anchor.origin_host))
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
        json!({"id":id,"name":name,"eTag":tag,"folder":{"childCount":0},"parentReference":{"driveId":"b!drive","id":parent},
            "webUrl":"https://contoso.sharepoint.com/sites/demo/Shared%20Documents"})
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
