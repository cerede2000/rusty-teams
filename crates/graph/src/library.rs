use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use session::{Method, Request, Scope};

use crate::client::Graph;
use crate::error::{Error, Result};
use crate::files::{DriveFolder, FILES_SCOPE};
use crate::urls;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "RawEntry")]
pub struct DriveEntry {
    pub drive_id: String,
    pub id: String,
    pub name: String,
    pub web_url: String,
    pub size: u64,
    pub modified_at: Option<DateTime<Utc>>,
    pub modified_by: Option<String>,
    pub child_count: Option<u64>,
    pub folder_color: Option<String>,
    pub download_url: Option<String>,
}

impl DriveEntry {
    pub fn is_folder(&self) -> bool {
        self.child_count.is_some()
    }

    fn fill_missing_drive_id(&mut self, drive_id: &str) {
        if self.drive_id.is_empty() {
            self.drive_id.push_str(drive_id);
        }
    }

    pub fn folder(&self) -> DriveFolder {
        DriveFolder {
            drive_id: self.drive_id.clone(),
            item_id: self.id.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEntry {
    id: String,
    name: String,
    #[serde(default)]
    web_url: String,
    #[serde(default)]
    size: u64,
    last_modified_date_time: Option<DateTime<Utc>>,
    last_modified_by: Option<RawActor>,
    folder: Option<RawFolder>,
    decorator: Option<serde_json::Value>,
    list_item: Option<serde_json::Value>,
    #[serde(default, rename = "@microsoft.graph.downloadUrl")]
    download_url: Option<String>,
    parent_reference: Option<RawParent>,
}

#[derive(Deserialize)]
struct RawActor {
    user: Option<RawIdentity>,
    application: Option<RawIdentity>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawIdentity {
    display_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFolder {
    #[serde(default)]
    child_count: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawParent {
    drive_id: Option<String>,
}

pub(crate) fn folder_icon_color(decorator: &serde_json::Value) -> Option<String> {
    decorator
        .get("iconColor")?
        .as_str()
        .filter(|color| !color.is_empty())
        .map(str::to_owned)
}

// SharePoint stores the folder palette index in a hidden list item field.
// The Graph fields expansion returns it as a decimal string.
pub(crate) fn folder_list_color(list_item: &serde_json::Value) -> Option<String> {
    let value = list_item.get("fields")?.get("_ColorHex")?;
    let index = match value {
        serde_json::Value::String(value) if value.is_empty() => 0,
        serde_json::Value::String(value) => value.parse::<usize>().ok()?,
        _ => usize::try_from(value.as_u64()?).ok()?,
    };
    const COLORS: [&str; 16] = [
        "yellow",
        "darkRed",
        "darkOrange",
        "darkGreen",
        "darkTeal",
        "darkBlue",
        "darkPurple",
        "darkPink",
        "gray",
        "lightRed",
        "lightOrange",
        "lightGreen",
        "lightTeal",
        "lightBlue",
        "lightPurple",
        "lightPink",
    ];
    COLORS.get(index).map(|color| (*color).to_owned())
}

fn can_retry_plain_listing(error: &Error) -> bool {
    matches!(
        error,
        Error::Session(session::Error::Api {
            status: 400 | 403 | 501,
            ..
        })
    )
}

impl From<RawEntry> for DriveEntry {
    fn from(raw: RawEntry) -> Self {
        let modified_by = raw.last_modified_by.and_then(|actor| {
            actor
                .user
                .or(actor.application)
                .and_then(|identity| identity.display_name)
        });
        let folder_color = if raw.folder.is_some() {
            raw.list_item
                .as_ref()
                .and_then(folder_list_color)
                .or_else(|| raw.decorator.as_ref().and_then(folder_icon_color))
        } else {
            None
        };
        DriveEntry {
            drive_id: raw
                .parent_reference
                .and_then(|parent| parent.drive_id)
                .unwrap_or_default(),
            id: raw.id,
            name: raw.name,
            web_url: raw.web_url,
            size: raw.size,
            modified_at: raw.last_modified_date_time,
            modified_by,
            child_count: raw.folder.map(|folder| folder.child_count),
            folder_color,
            download_url: raw.download_url.filter(|url| !url.is_empty()),
        }
    }
}

/// Identity and version shown to the user before replacing a library file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryConflict {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub e_tag: String,
    #[serde(default)]
    file: Option<serde_json::Value>,
}

impl LibraryConflict {
    pub fn can_replace(&self) -> bool {
        self.file.as_ref().is_some_and(serde_json::Value::is_object)
            && !self.id.is_empty()
            && !self.e_tag.is_empty()
            && self.e_tag != "*"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryUpload {
    Create,
    KeepBoth,
    Replace(LibraryConflict),
}

/// Safe operational events for the UI and local diagnostics, never names, URLs or IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryUploadEvent {
    Phase(&'static str),
    Progress {
        sent: u64,
        total: u64,
        percent: u8,
    },
    Fragment {
        start: u64,
        bytes: u64,
        status: Option<u16>,
        elapsed_ms: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryTransfer {
    Move,
    Copy,
}

fn transfer_destination(
    parent: &DriveFolder,
    item: &LibraryConflict,
    target: &DriveFolder,
    action: LibraryTransfer,
) -> Result<()> {
    if target.item_id.is_empty()
        || target.drive_id.is_empty()
        || target == parent
        || (target.drive_id == parent.drive_id && target.item_id == item.id)
        || (action == LibraryTransfer::Move && target.drive_id != parent.drive_id)
    {
        return Err(Error::Upload("invalid transfer destination".into()));
    }
    Ok(())
}

fn checked_folder(body: serde_json::Value, drive_id: &str) -> Result<DriveFolder> {
    let root = body["root"].is_object();
    let entry: DriveEntry = serde_json::from_value(body)?;
    if !entry.is_folder()
        || entry.id.is_empty()
        || (entry.drive_id != drive_id && !(root && entry.drive_id.is_empty()))
    {
        return Err(Error::Upload(
            "destination is not a folder in the selected drive".into(),
        ));
    }
    Ok(DriveFolder {
        drive_id: drive_id.to_owned(),
        item_id: entry.id,
    })
}

/// A queued response is not a successful copy. Require the monitor's new item ID and
/// independently verify it at the chosen destination before claiming success.
fn copy_state(body: &serde_json::Value, destination: &DriveFolder) -> Result<Option<String>> {
    match body["status"].as_str() {
        Some("completed") => body["resourceId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(|id| Some(id.to_owned()))
            .ok_or_else(|| {
                Error::Upload("copy completed without a verifiable item identity".into())
            }),
        Some("notStarted" | "inProgress" | "updating" | "waiting") => Ok(None),
        Some("failed" | "deletePending" | "deleteFailed") => {
            Err(Error::Upload("server-side copy failed".into()))
        }
        None if body["id"].as_str().is_some() && body["parentReference"].is_object() => {
            Ok(Some(child_version(body.clone(), destination)?.id))
        }
        _ => Err(Error::Upload(
            "copy completion could not be verified".into(),
        )),
    }
}

fn child_version(body: serde_json::Value, parent: &DriveFolder) -> Result<LibraryConflict> {
    let identity = &body["parentReference"];
    if identity["id"].as_str() != Some(parent.item_id.as_str())
        || identity["driveId"].as_str() != Some(parent.drive_id.as_str())
    {
        return Err(Error::Upload("the item is not in this folder".into()));
    }
    let item: LibraryConflict = serde_json::from_value(body)?;
    if item.id.is_empty() || item.id == parent.item_id {
        return Err(Error::Upload("invalid library item".into()));
    }
    Ok(item)
}

fn guarded_item_request(
    parent: &DriveFolder,
    item: &LibraryConflict,
    method: Method,
    body: Option<serde_json::Value>,
) -> Result<Request> {
    if item.id.is_empty() || item.id == parent.item_id || item.e_tag.is_empty() || item.e_tag == "*"
    {
        return Err(Error::Upload(
            "the item has no safe version to change".into(),
        ));
    }
    Ok(Request {
        method,
        body,
        headers: vec![("If-Match".into(), item.e_tag.clone())],
        ..Request::get(urls::drive_item(&parent.drive_id, &item.id))
    })
}

impl Graph {
    pub async fn channel_files_root(&self, team_id: &str, channel_id: &str) -> Result<DriveEntry> {
        let body = self
            .get(
                &urls::channel_files_folder(team_id, channel_id),
                &Scope::graph(FILES_SCOPE),
            )
            .await?;
        let entry: DriveEntry = serde_json::from_value(body)?;
        if entry.drive_id.is_empty() {
            return Err(Error::Upload("the channel folder has no drive".into()));
        }
        Ok(entry)
    }

    pub async fn list_children(&self, folder: &DriveFolder) -> Result<Vec<DriveEntry>> {
        let scope = Scope::graph(FILES_SCOPE);
        let mut entries: Vec<DriveEntry> = match self
            .get_all(
                &urls::folder_children_with_colors(&folder.drive_id, &folder.item_id),
                scope.clone(),
            )
            .await
        {
            Ok(entries) => entries,
            // Some drives or delegated scopes may not support expanding listItem.
            Err(error) if can_retry_plain_listing(&error) => {
                self.get_all(
                    &urls::folder_children(&folder.drive_id, &folder.item_id),
                    scope,
                )
                .await?
            }
            Err(error) => return Err(error),
        };
        for entry in &mut entries {
            entry.fill_missing_drive_id(&folder.drive_id);
        }
        Ok(entries)
    }

    pub async fn library_conflict(
        &self,
        parent: &DriveFolder,
        name: &str,
    ) -> Result<Option<LibraryConflict>> {
        match self
            .session()
            .request(
                Method::Get,
                &urls::folder_item(&parent.drive_id, &parent.item_id, name),
                &Scope::graph(FILES_SCOPE),
                None,
            )
            .await
        {
            Ok(answer) => Ok(Some(child_version(answer.body, parent)?)),
            Err(session::Error::Api { status: 404, .. }) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn checked_library_item(
        &self,
        parent: &DriveFolder,
        entry: &DriveEntry,
    ) -> Result<LibraryConflict> {
        if entry.drive_id != parent.drive_id || entry.id == parent.item_id {
            return Err(Error::Upload("invalid library item".into()));
        }
        let item = self
            .library_conflict(parent, &entry.name)
            .await?
            .filter(|item| item.id == entry.id && item.name == entry.name)
            .ok_or_else(|| Error::Upload("the selected item changed; refresh the folder".into()))?;
        Ok(item)
    }

    pub async fn rename_library_item(
        &self,
        parent: &DriveFolder,
        entry: &DriveEntry,
        name: &str,
    ) -> Result<()> {
        let item = self.checked_library_item(parent, entry).await?;
        let request =
            guarded_item_request(parent, &item, Method::Patch, Some(json!({"name": name})))?;
        self.session()
            .send(request, &Scope::graph(FILES_SCOPE))
            .await?;
        Ok(())
    }

    pub async fn delete_library_item(
        &self,
        parent: &DriveFolder,
        entry: &DriveEntry,
    ) -> Result<()> {
        let item = self.checked_library_item(parent, entry).await?;
        let request = guarded_item_request(parent, &item, Method::Delete, None)?;
        self.session()
            .send(request, &Scope::graph(FILES_SCOPE))
            .await?;
        Ok(())
    }

    pub async fn library_destination(&self, folder: &DriveFolder) -> Result<DriveFolder> {
        let url = if folder.item_id == "root" {
            urls::drive_root_item(&folder.drive_id)
        } else {
            urls::drive_item(&folder.drive_id, &folder.item_id)
        };
        let body = self.get(&url, &Scope::graph(FILES_SCOPE)).await?;
        if folder.item_id == "root" && !body["root"].is_object() {
            return Err(Error::Upload("drive root could not be verified".into()));
        }
        let resolved = checked_folder(body, &folder.drive_id)?;
        if folder.item_id != "root" && folder.item_id != resolved.item_id {
            return Err(Error::Upload("destination folder identity changed".into()));
        }
        Ok(resolved)
    }

    /// Existing folders may be reused, but a file or a concurrent conflicting creation is
    /// never replaced or silently renamed while importing a folder tree.
    pub async fn ensure_library_folder(
        &self,
        parent: &DriveFolder,
        name: &str,
    ) -> Result<DriveFolder> {
        let scope = Scope::graph(FILES_SCOPE);
        let url = urls::folder_item(&parent.drive_id, &parent.item_id, name);
        let session = self.session();
        match session.request(Method::Get, &url, &scope, None).await {
            Ok(answer) => {
                let version = child_version(answer.body.clone(), parent)?;
                if !version.name.eq_ignore_ascii_case(name) {
                    return Err(Error::Upload("existing folder name changed".into()));
                }
                return checked_folder(answer.body, &parent.drive_id);
            }
            Err(session::Error::Api { status: 404, .. }) => {}
            Err(error) => return Err(error.into()),
        }
        let answer = match session
            .request(
                Method::Post,
                &urls::folder_create(&parent.drive_id, &parent.item_id),
                &scope,
                Some(json!({
                    "name": name, "folder": {}, "@microsoft.graph.conflictBehavior": "fail",
                })),
            )
            .await
        {
            Ok(answer) => answer,
            Err(session::Error::Api { status: 409, .. }) => {
                session.request(Method::Get, &url, &scope, None).await?
            }
            Err(error) => return Err(error.into()),
        };
        let version = child_version(answer.body.clone(), parent)?;
        if !version.name.eq_ignore_ascii_case(name) {
            return Err(Error::Upload("created folder name changed".into()));
        }
        checked_folder(answer.body, &parent.drive_id)
    }

    /// Server-side move in one drive or copy to another accessible drive. No copy-then-delete.
    /// A collision fails closed. Copy completion is reported only from the service monitor.
    pub async fn transfer_library_item(
        &self,
        parent: &DriveFolder,
        entry: &DriveEntry,
        destination: &DriveFolder,
        action: LibraryTransfer,
    ) -> Result<()> {
        let item = self.checked_library_item(parent, entry).await?;
        let target = self.library_destination(destination).await?;
        transfer_destination(parent, &item, &target, action)?;
        // Refuse the selected folder and its descendants, even when a caller bypasses the picker.
        if entry.is_folder() && target.drive_id == parent.drive_id {
            let mut ancestor = target.item_id.clone();
            for _ in 0..128 {
                if ancestor == item.id {
                    return Err(Error::Upload(
                        "a folder cannot be transferred into itself".into(),
                    ));
                }
                let body = self
                    .get(
                        &urls::drive_item(&target.drive_id, &ancestor),
                        &Scope::graph(FILES_SCOPE),
                    )
                    .await?;
                if body["root"].is_object() {
                    break;
                }
                let next = body["parentReference"]["id"].as_str().ok_or_else(|| {
                    Error::Upload("cannot verify the destination ancestry".into())
                })?;
                if next == ancestor {
                    return Err(Error::Upload("invalid destination ancestry".into()));
                }
                // Refuse unbounded or cyclic ancestry if the drive root was not reached.
                ancestor = next.to_owned();
            }
            let body = self
                .get(
                    &urls::drive_item(&target.drive_id, &ancestor),
                    &Scope::graph(FILES_SCOPE),
                )
                .await?;
            if !body["root"].is_object() {
                return Err(Error::Upload(
                    "cannot verify the destination ancestry".into(),
                ));
            }
        }
        if self.library_conflict(&target, &item.name).await?.is_some() {
            return Err(Error::LibraryConflictChanged);
        }
        let scope = Scope::graph(FILES_SCOPE);
        let session = self.session();
        let parent_ref = json!({"driveId": target.drive_id, "id": target.item_id});
        match action {
            LibraryTransfer::Move => {
                let request = guarded_item_request(
                    parent,
                    &item,
                    Method::Patch,
                    Some(json!({
                        "parentReference": parent_ref,
                    })),
                )?;
                let answer = session.send(request, &scope).await?;
                if child_version(answer.body, &target)?.id != item.id {
                    return Err(Error::Upload("move identity could not be verified".into()));
                }
            }
            LibraryTransfer::Copy => {
                if self.checked_library_item(parent, entry).await? != item {
                    return Err(Error::LibraryConflictChanged);
                }
                let answer = session
                    .request(
                        Method::Post,
                        &format!(
                            "{}/copy?%40microsoft.graph.conflictBehavior=fail",
                            urls::drive_item(&parent.drive_id, &item.id)
                        ),
                        &scope,
                        Some(json!({"parentReference": parent_ref})),
                    )
                    .await?;
                let monitor = answer.body["location"]
                    .as_str()
                    .and_then(session::trusted_url::copy_monitor_url)
                    .ok_or_else(|| {
                        Error::Upload(
                            "copy was submitted but its completion cannot be verified; refresh the destination"
                                .into(),
                        )
                    })?;
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
                let copied_id = loop {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(Error::Upload(
                            "copy may still be running; refresh the destination before retrying"
                                .into(),
                        ));
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    let response = session
                        .send(
                            Request {
                                anonymous: true,
                                ..Request::get(monitor.as_str())
                            },
                            &scope,
                        )
                        .await?;
                    if response.status == 202 && response.body.is_null() {
                        continue;
                    }
                    if let Some(id) = copy_state(&response.body, &target)? {
                        break id;
                    }
                };
                if (target.drive_id == parent.drive_id && copied_id == item.id)
                    || self
                        .library_conflict(&target, &item.name)
                        .await?
                        .is_none_or(|copy| copy.id != copied_id)
                {
                    return Err(Error::Upload(
                        "copy completion could not be verified at the destination".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub async fn create_folder(&self, parent: &DriveFolder, name: &str) -> Result<DriveEntry> {
        let answer = self
            .session()
            .request(
                Method::Post,
                &urls::folder_create(&parent.drive_id, &parent.item_id),
                &Scope::graph(FILES_SCOPE),
                Some(json!({
                    "name": name,
                    "folder": {},
                    "@microsoft.graph.conflictBehavior": "rename",
                })),
            )
            .await?;
        let mut entry: DriveEntry = serde_json::from_value(answer.body)?;
        entry.fill_missing_drive_id(&parent.drive_id);
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use session::Scope;

    use super::*;
    use crate::page::Page;

    fn page(body: serde_json::Value) -> Page<DriveEntry> {
        Page::parse(body, Scope::graph(FILES_SCOPE)).unwrap()
    }

    #[test]
    fn transfer_rejects_source_folder_same_destination_and_cross_drive_move() {
        let parent = DriveFolder {
            drive_id: "drive".into(),
            item_id: "parent".into(),
        };
        let item = child_version(
            json!({
                "id": "item", "name": "folder", "folder": {}, "eTag": "v1",
                "parentReference": {"driveId": "drive", "id": "parent"}
            }),
            &parent,
        )
        .unwrap();
        let same = DriveFolder {
            drive_id: "drive".into(),
            item_id: "item".into(),
        };
        let other = DriveFolder {
            drive_id: "other".into(),
            item_id: "target".into(),
        };
        assert!(transfer_destination(&parent, &item, &parent, LibraryTransfer::Copy).is_err());
        assert!(transfer_destination(&parent, &item, &same, LibraryTransfer::Move).is_err());
        assert!(transfer_destination(&parent, &item, &other, LibraryTransfer::Move).is_err());
        assert!(transfer_destination(&parent, &item, &other, LibraryTransfer::Copy).is_ok());
    }

    #[test]
    fn root_lookup_allows_omitted_parent_but_refuses_a_conflicting_drive() {
        let body = json!({"id":"actual-root", "name":"Root", "root":{}, "folder":{}});
        assert_eq!(
            checked_folder(body.clone(), "drive").unwrap().item_id,
            "actual-root"
        );
        let mut wrong = body;
        wrong["parentReference"] = json!({"driveId":"other"});
        assert!(checked_folder(wrong, "drive").is_err());
        assert!(checked_folder(json!({"id":"x","name":"Folder","folder":{}}), "drive").is_err());
    }

    #[test]
    fn copy_monitor_does_not_claim_queued_or_failed_copies_are_complete() {
        let target = DriveFolder {
            drive_id: "drive".into(),
            item_id: "parent".into(),
        };
        assert_eq!(
            copy_state(&json!({"status":"inProgress"}), &target).unwrap(),
            None
        );
        assert_eq!(
            copy_state(&json!({"status":"completed","resourceId":"new"}), &target).unwrap(),
            Some("new".to_owned())
        );
        assert!(copy_state(&json!({"status":"completed"}), &target).is_err());
        assert!(copy_state(&json!({"status":"failed"}), &target).is_err());
        assert!(copy_state(&json!({}), &target).is_err());
        assert!(
            copy_state(
                &json!({"id":"x","name":"X","parentReference":{"driveId":"other","id":"parent"}}),
                &target
            )
            .is_err()
        );
    }

    #[test]
    fn library_writes_are_bound_to_the_parent_identity_and_version() {
        let parent = DriveFolder {
            drive_id: "drive".into(),
            item_id: "parent".into(),
        };
        let mut body = json!({
            "id": "item", "name": "a.docx", "eTag": "version",
            "file": {}, "parentReference": {"id": "parent", "driveId": "drive"}
        });
        let item = child_version(body.clone(), &parent).unwrap();
        assert!(item.can_replace());
        let request = guarded_item_request(&parent, &item, Method::Delete, None).unwrap();
        assert_eq!(
            request.headers,
            vec![("If-Match".to_owned(), "version".to_owned())]
        );
        assert!(request.url.ends_with("/drives/drive/items/item"));
        body["parentReference"]["id"] = json!("elsewhere");
        assert!(child_version(body.clone(), &parent).is_err());
        body["parentReference"]["id"] = json!("parent");
        body["id"] = json!("parent");
        assert!(child_version(body.clone(), &parent).is_err());
        body["id"] = json!("item");
        body["eTag"] = json!("");
        let item = child_version(body.clone(), &parent).unwrap();
        assert!(!item.can_replace());
        assert!(guarded_item_request(&parent, &item, Method::Delete, None).is_err());
        body["eTag"] = json!("version");
        body["file"] = serde_json::Value::Null;
        assert!(!child_version(body, &parent).unwrap().can_replace());
    }

    #[test]
    fn children_parse_files_and_folders() {
        let parsed = page(json!({"value": [
            {
                "id": "f1", "name": "Plans", "webUrl": "https://x/Plans", "size": 0,
                "folder": {"childCount": 3},
                "lastModifiedDateTime": "2026-10-01T08:30:00Z",
                "lastModifiedBy": {"user": {"displayName": "Mara Lindqvist"}},
                "parentReference": {"driveId": "b!d"}
            },
            {
                "id": "i1", "name": "Plan.pdf", "webUrl": "https://x/Plan.pdf", "size": 2048,
                "file": {"mimeType": "application/pdf"},
                "@microsoft.graph.downloadUrl": "https://dl.example/plan",
                "lastModifiedBy": {"application": {"displayName": "Flow"}},
                "parentReference": {"driveId": "b!d"}
            }
        ]}));
        let [folder, file] = parsed.items.as_slice() else {
            panic!("two entries");
        };
        assert!(folder.is_folder());
        assert_eq!(folder.child_count, Some(3));
        assert_eq!(folder.modified_by.as_deref(), Some("Mara Lindqvist"));
        assert_eq!(folder.folder().drive_id, "b!d");
        assert!(!file.is_folder());
        assert_eq!(file.size, 2048);
        assert_eq!(file.modified_by.as_deref(), Some("Flow"));
        assert_eq!(
            file.download_url.as_deref(),
            Some("https://dl.example/plan")
        );
        assert_eq!(file.modified_at, None);
    }

    #[test]
    fn folder_colors_are_optional_and_do_not_affect_listing() {
        let entries = page(json!({"value": [
            {"id": "red", "name": "Red", "folder": {}, "decorator": {"iconColor": "darkRed"}},
            {"id": "plain", "name": "Plain", "folder": {}},
            {"id": "unknown", "name": "Unknown", "folder": {}, "decorator": {"iconColor": "futureColor"}},
            {"id": "invalid", "name": "Invalid", "folder": {}, "decorator": {"iconColor": 42}},
            {"id": "null", "name": "Null", "folder": {}, "decorator": null},
            {"id": "file", "name": "File.pdf", "decorator": {"iconColor": "darkOrange"}}
        ]})).items;
        assert_eq!(entries[0].folder_color.as_deref(), Some("darkRed"));
        assert_eq!(entries[1].folder_color, None);
        assert_eq!(entries[2].folder_color.as_deref(), Some("futureColor"));
        assert_eq!(entries[3].folder_color, None);
        assert_eq!(entries[4].folder_color, None);
        assert_eq!(entries[5].folder_color, None);
    }

    #[test]
    fn sharepoint_palette_indices_are_decoded() {
        let colors = [
            "yellow",
            "darkRed",
            "darkOrange",
            "darkGreen",
            "darkTeal",
            "darkBlue",
            "darkPurple",
            "darkPink",
            "gray",
            "lightRed",
            "lightOrange",
            "lightGreen",
            "lightTeal",
            "lightBlue",
            "lightPurple",
            "lightPink",
        ];
        for (index, color) in colors.iter().enumerate() {
            for value in [json!(index.to_string()), json!(index)] {
                let item = json!({"fields": {"_ColorHex": value}});
                assert_eq!(folder_list_color(&item).as_deref(), Some(*color));
            }
        }
        assert_eq!(
            folder_list_color(&json!({"fields": {"_ColorHex": ""}})).as_deref(),
            Some("yellow")
        );
        for value in [
            json!(null),
            json!("unknown"),
            json!(16),
            json!(-1),
            json!(false),
            json!({}),
        ] {
            assert_eq!(
                folder_list_color(&json!({"fields": {"_ColorHex": value}})),
                None
            );
        }
        assert_eq!(folder_list_color(&json!({"fields": {}})), None);
    }

    #[test]
    fn expanded_list_items_preserve_download_urls_and_use_decorator_as_fallback() {
        let entries = page(json!({"value": [
            {"id": "a", "name": "Folder", "folder": {}, "listItem": {"fields": {"_ColorHex": "5"}}, "decorator": {"iconColor": "darkRed"}},
            {"id": "b", "name": "Folder", "folder": {}, "listItem": {"fields": {"_ColorHex": "invalid"}}, "decorator": {"iconColor": "darkRed"}},
            {"id": "c", "name": "File.pdf", "file": {}, "listItem": {"fields": {"_ColorHex": "5"}}, "@microsoft.graph.downloadUrl": "https://dl.example/file"},
            {"id": "d", "name": "Folder", "folder": {}, "listItem": null}
        ]})).items;
        assert_eq!(entries[0].folder_color.as_deref(), Some("darkBlue"));
        assert_eq!(entries[1].folder_color.as_deref(), Some("darkRed"));
        assert_eq!(entries[2].folder_color, None);
        assert_eq!(
            entries[2].download_url.as_deref(),
            Some("https://dl.example/file")
        );
        assert_eq!(entries[3].folder_color, None);
    }

    #[test]
    fn only_unsupported_or_denied_expansion_retries_the_plain_listing() {
        for status in [400, 403, 501] {
            let error = session::Error::api(status, "url", json!({})).into();
            assert!(can_retry_plain_listing(&error));
        }
        for status in [401, 404, 429, 500, 503] {
            let error = session::Error::api(status, "url", json!({})).into();
            assert!(!can_retry_plain_listing(&error));
        }
        assert!(!can_retry_plain_listing(&Error::ForeignNextLink));
    }

    #[test]
    fn listing_fills_missing_drive_ids_and_keeps_explicit_ones() {
        let mut entries = page(json!({"value": [
            {"id": "subfolder", "name": "Subfolder", "folder": {}},
            {"id": "other", "name": "Other", "folder": {}, "parentReference": {"driveId": "other-drive"}}
        ]})).items;
        for entry in &mut entries {
            entry.fill_missing_drive_id("parent-drive");
        }
        assert_eq!(entries[0].folder().drive_id, "parent-drive");
        assert_eq!(entries[1].folder().drive_id, "other-drive");
    }

    #[test]
    fn a_next_link_continues_the_listing() {
        let first = page(json!({
            "value": [{"id": "1", "name": "a"}],
            "@odata.nextLink": "https://graph.microsoft.com/v1.0/drives/d/items/i/children?$skiptoken=x"
        }));
        let last = page(json!({"value": [{"id": "2", "name": "b"}]}));
        assert!(first.next_link.is_some());
        assert!(last.next_link.is_none());
    }

    #[test]
    fn listing_keeps_the_download_url_by_not_selecting_fields() {
        let url = urls::folder_children("b!d", "01ABC");
        assert!(url.ends_with("/children?$top=200"));
        assert!(!url.contains("$select"));
        let expanded = urls::folder_children_with_colors("b!d", "01ABC");
        assert_eq!(
            expanded,
            format!("{url}&$expand=listItem($expand=fields($select=_ColorHex))")
        );
    }
}
