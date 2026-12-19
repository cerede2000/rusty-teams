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

impl From<RawEntry> for DriveEntry {
    fn from(raw: RawEntry) -> Self {
        let modified_by = raw.last_modified_by.and_then(|actor| {
            actor
                .user
                .or(actor.application)
                .and_then(|identity| identity.display_name)
        });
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
        let mut entries: Vec<DriveEntry> = self
            .get_all(
                &urls::folder_children(&folder.drive_id, &folder.item_id),
                Scope::graph(FILES_SCOPE),
            )
            .await?;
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
    }
}
