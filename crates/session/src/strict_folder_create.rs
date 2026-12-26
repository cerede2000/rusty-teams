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
use std::{collections::HashSet, fmt, fmt::Write as _};

const MAX_ANCESTORS: usize = 16;
const MAX_USED_IDS: usize = 500;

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
    !name.is_empty() && name.len()<=255 && name.encode_utf16().count()<=255 && name.trim()==name
        && !name.ends_with('.') && !matches!(name,"."|"..")
        && !name.chars().any(|c|c.is_control()||matches!(c,'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}'|
            '"'|'*'|':'|'<'|'>'|'?'|'/'|'\\'|'|'))
}

fn new_name(name: &str) -> bool {
    if !safe_name(name)
        || name.starts_with('.')
        || name.starts_with("~$")
        || name.starts_with(['゛', 'ဧ'])
        || name.contains(['#', '%'])
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    let stem = lower.split('.').next().unwrap_or("").trim_end();
    !lower.contains("_vti_")
        && !matches!(lower.as_str(), "desktop.ini" | "forms")
        && !matches!(stem, "con" | "prn" | "aux" | "nul" | "conin$" | "conout$")
        && !["com", "lpt"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                (suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_digit())
                    || matches!(suffix, "¹" | "²" | "³")
            })
        })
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
    Ok(host.into())
}

fn valid_origin_host(host: &str) -> bool {
    host.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        && origin(&format!("https://{host}/")).is_ok_and(|actual| actual == host)
}

#[derive(Clone)]
pub struct FolderCreateAnchor {
    key: (u64, u64),
    drive: String,
    item: String,
    parent: String,
    name: String,
    initial_e_tag: String,
    origin_host: String,
}
impl FolderCreateAnchor {
    /// Caller must first verify the original channel anchor/crumb chain in
    /// the current native account, rather than deriving this from a linked
    /// folder. This initial lot only permits ordinary non-root folders.
    pub fn new(
        key: (u64, u64),
        drive: &str,
        item: &str,
        parent: &str,
        name: &str,
        e_tag: &str,
        origin_host: &str,
    ) -> Result<Self> {
        if ![drive, item, parent].into_iter().all(path_id)
            || item == parent
            || !safe_name(name)
            || !valid_tag(e_tag)
            || !valid_origin_host(origin_host)
        {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        Ok(Self {
            key,
            drive: drive.into(),
            item: item.into(),
            parent: parent.into(),
            name: name.into(),
            initial_e_tag: e_tag.into(),
            origin_host: origin_host.into(),
        })
    }
}

/// A verified receipt is only constructed by the module's response projector.
/// The eventual native transport will call it solely for an actual 201 and
/// an independent fixed Graph GET. Creation eTag is an observation: it can
/// legitimately change when our own children are subsequently added.
#[derive(Clone)]
pub struct StrictCreatedFolder {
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
    pub fn new(
        anchor: &FolderCreateAnchor,
        ancestors: &[StrictCreatedFolder],
        used_ids: &[String],
        name: &str,
    ) -> Result<Self> {
        if ancestors.len() > MAX_ANCESTORS || used_ids.len() > MAX_USED_IDS || !new_name(name) {
            return Err(StrictFolderCreateError::InvalidInput);
        }
        let mut used = HashSet::new();
        for id in used_ids {
            if !path_id(id)
                || id == &anchor.item
                || id == &anchor.parent
                || !used.insert(id.clone())
            {
                return Err(StrictFolderCreateError::InvalidInput);
            }
        }
        let mut previous = anchor.item.as_str();
        let mut chain_ids = HashSet::new();
        for folder in ancestors {
            if folder.key != anchor.key
                || folder.drive != anchor.drive
                || folder.origin_host != anchor.origin_host
                || folder.parent != previous
                || !used.contains(&folder.item)
                || !chain_ids.insert(folder.item.as_str())
                || !new_name(&folder.name)
                || !valid_tag(&folder.e_tag)
            {
                return Err(StrictFolderCreateError::InvalidInput);
            }
            previous = &folder.item;
        }
        used.insert(anchor.item.clone());
        used.insert(anchor.parent.clone());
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

fn verify_ancestry(
    target: &StrictFolderCreateTarget,
    root: &Value,
    ancestors: &[Value],
    before_first_dispatch: bool,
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
    if before_first_dispatch
        && target.ancestors.is_empty()
        && text(root, "eTag")? != anchor.initial_e_tag
    {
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
    {
        return Err(invalid());
    }
    Ok(StrictCreatedFolder {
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
    fn anchor() -> FolderCreateAnchor {
        FolderCreateAnchor::new(
            (1, 2),
            "b!drive",
            "original",
            "channel-parent",
            "Documents",
            "v1",
            "contoso.sharepoint.com",
        )
        .unwrap()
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
        ] {
            assert!(StrictFolderCreateTarget::new(&anchor(), &[], &[], name).is_err());
        }
        assert!(
            FolderCreateAnchor::new(
                (1, 2),
                "b!drive",
                "root",
                "root",
                "Documents",
                "v",
                "contoso.sharepoint.com"
            )
            .is_err()
        );
        assert!(
            FolderCreateAnchor::new(
                (1, 2),
                "b!drive",
                "original",
                "parent",
                "Documents",
                "v",
                "contoso-my.sharepoint.com"
            )
            .is_err()
        );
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
        let child =
            StrictFolderCreateTarget::new(&anchor(), &[receipt], &["generated".into()], "Child")
                .unwrap();
        assert_eq!(child.current_parent(), "generated");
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
