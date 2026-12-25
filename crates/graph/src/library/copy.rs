use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use session::Scope;
use session::trusted_url::{sharepoint_copy_monitor_url, sharepoint_copy_origin};

use super::{DriveEntry, same_library_version};
use crate::client::Graph;
use crate::error::{Error, Result};
use crate::files::{DriveFolder, FILES_SCOPE};
use crate::urls;

/// Read-only preparation for a copy to an immediate child folder in the same
/// library. No request in this module creates, moves, overwrites or deletes an
/// item. A fresh source eTag is not a server-side snapshot of the copied version.
pub struct LibraryCopyPreparation {
    source_id: String,
    parent: DriveFolder,
    destination: DriveFolder,
    name: String,
    size: u64,
    origin: String,
}

/// A completed monitor response identifies an item to verify, not confirmed
/// success. Do not follow resourceLocation or a redirect from the monitor.
#[derive(Debug, PartialEq, Eq)]
pub enum LibraryCopyProgress {
    Pending,
    VerifyItem(String),
    Conflict,
    Failed,
    Unconfirmed,
}

fn path_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'!' | b'-' | b'_'))
}

fn absent(raw: &Value, facet: &str) -> bool {
    raw.get(facet).is_none_or(Value::is_null)
}

fn ordinary_file(raw: &Value) -> bool {
    raw.get("file").is_some_and(Value::is_object)
        && ["folder", "package", "remoteItem", "root", "deleted"]
            .iter()
            .all(|facet| absent(raw, facet))
}

fn ordinary_folder(raw: &Value) -> bool {
    raw.get("folder").is_some_and(Value::is_object)
        && ["file", "package", "remoteItem", "root", "deleted"]
            .iter()
            .all(|facet| absent(raw, facet))
}

fn candidate_children(parent: &DriveFolder, source: &DriveEntry, destination: &DriveEntry) -> bool {
    path_id(&parent.drive_id)
        && path_id(&parent.item_id)
        && path_id(&source.id)
        && path_id(&destination.id)
        && !source.is_folder()
        && destination.is_folder()
        && source.can_modify_in(parent)
        && destination.can_modify_in(parent)
        && source.id != destination.id
        && !source.name.trim().is_empty()
        && !destination.name.trim().is_empty()
}

impl LibraryCopyPreparation {
    fn from_fresh(
        parent: &DriveFolder,
        source: &DriveEntry,
        destination: &DriveEntry,
        source_raw: Value,
        destination_raw: Value,
    ) -> Result<Self> {
        if !candidate_children(parent, source, destination)
            || !ordinary_file(&source_raw)
            || !ordinary_folder(&destination_raw)
            || source_raw.get("size").and_then(Value::as_u64) != Some(source.size)
        {
            return Err(Error::LibraryItemChanged);
        }
        let fresh_source: DriveEntry =
            serde_json::from_value(source_raw).map_err(|_| Error::LibraryItemChanged)?;
        let fresh_destination: DriveEntry =
            serde_json::from_value(destination_raw).map_err(|_| Error::LibraryItemChanged)?;
        if !same_library_version(parent, source, &fresh_source)
            || !same_library_version(parent, destination, &fresh_destination)
        {
            return Err(Error::LibraryItemChanged);
        }
        let origin =
            sharepoint_copy_origin(&fresh_source.web_url).ok_or(Error::LibraryItemChanged)?;
        if sharepoint_copy_origin(&fresh_destination.web_url).as_ref() != Some(&origin) {
            return Err(Error::LibraryItemChanged);
        }
        Ok(Self {
            source_id: source.id.clone(),
            parent: parent.clone(),
            destination: destination.folder(),
            name: source.name.clone(),
            size: source.size,
            origin,
        })
    }

    /// The caller must pass the actual 202 response Location header, not a
    /// location property in the body. The URL is only for anonymous, no-redirect
    /// monitoring and never for logging, clipboard, persistence or a browser.
    pub fn accepts_monitor_location(&self, status: u16, location_header: &str) -> bool {
        status == 202 && sharepoint_copy_monitor_url(&self.origin, location_header).is_some()
    }

    /// Read only known status shapes. 100% is not sufficient. A 303 with no
    /// verified ID remains unconfirmed and its Location must not be followed.
    pub fn classify_monitor(&self, status: u16, body: &Value) -> LibraryCopyProgress {
        if !matches!(status, 200 | 202) {
            return LibraryCopyProgress::Unconfirmed;
        }
        match body.get("status").and_then(Value::as_str) {
            Some("notStarted" | "inProgress" | "waiting") if absent(body, "error") => {
                LibraryCopyProgress::Pending
            }
            Some("completed") if absent(body, "error") => body
                .get("resourceId")
                .and_then(Value::as_str)
                .filter(|id| self.new_item_id(id))
                .map_or(LibraryCopyProgress::Unconfirmed, |id| {
                    LibraryCopyProgress::VerifyItem(id.to_owned())
                }),
            Some("failed") => {
                if body.pointer("/error/code").and_then(Value::as_str) == Some("nameAlreadyExists")
                {
                    LibraryCopyProgress::Conflict
                } else {
                    LibraryCopyProgress::Failed
                }
            }
            _ => LibraryCopyProgress::Unconfirmed,
        }
    }

    fn new_item_id(&self, id: &str) -> bool {
        path_id(id)
            && id != self.source_id
            && id != self.parent.item_id
            && id != self.destination.item_id
    }

    fn verifies_result(&self, id: &str, raw: Value) -> bool {
        if !self.new_item_id(id)
            || !ordinary_file(&raw)
            || raw.get("size").and_then(Value::as_u64) != Some(self.size)
        {
            return false;
        }
        let Ok(current) = serde_json::from_value::<DriveEntry>(raw) else {
            return false;
        };
        current.id == id
            && current.name == self.name
            && current.drive_id == self.destination.drive_id
            && current.parent_item_id.as_deref() == Some(self.destination.item_id.as_str())
            && current.size == self.size
            && sharepoint_copy_origin(&current.web_url).as_ref() == Some(&self.origin)
    }
}

impl Graph {
    /// Read-only GET checks of both selected direct children. This does not
    /// acquire a lock and makes no promise that an asynchronous copy later
    /// uses the same revision. The eventual submission must be fail-on-conflict
    /// and use a strict one-shot transport, not ordinary Session retries.
    pub async fn prepare_library_copy(
        &self,
        parent: &DriveFolder,
        source: &DriveEntry,
        destination: &DriveEntry,
        cancelled: &AtomicBool,
    ) -> Result<Option<LibraryCopyPreparation>> {
        if !candidate_children(parent, source, destination) {
            return Err(Error::LibraryItemChanged);
        }
        let stopped = || cancelled.load(Ordering::Acquire);
        if stopped() {
            return Ok(None);
        }
        let scope = Scope::graph(FILES_SCOPE);
        let source_raw = self
            .get(&urls::drive_item(&parent.drive_id, &source.id), &scope)
            .await?;
        if stopped() {
            return Ok(None);
        }
        let destination_raw = self
            .get(&urls::drive_item(&parent.drive_id, &destination.id), &scope)
            .await?;
        if stopped() {
            return Ok(None);
        }
        LibraryCopyPreparation::from_fresh(parent, source, destination, source_raw, destination_raw)
            .map(Some)
    }

    /// Independently verify the resource ID from a completed report obtained
    /// at the validated original monitor URL with a fresh Graph GET.
    /// Never fetch the monitor's resourceLocation.
    /// The size check is a conservative consistency check, not content proof.
    pub async fn verify_library_copy_result(
        &self,
        preparation: &LibraryCopyPreparation,
        resource_id: &str,
    ) -> Result<bool> {
        if !preparation.new_item_id(resource_id) {
            return Ok(false);
        }
        let raw = self
            .get(
                &urls::drive_item(&preparation.destination.drive_id, resource_id),
                &Scope::graph(FILES_SCOPE),
            )
            .await?;
        Ok(preparation.verifies_result(resource_id, raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> (DriveFolder, DriveEntry, DriveEntry, Value, Value) {
        let parent = DriveFolder {
            drive_id: "b!drive".into(),
            item_id: "parent".into(),
        };
        let source = json!({
            "id": "source", "name": "Report.docx", "size": 42, "file": {}, "eTag": "\"v1\"",
            "webUrl": "https://contoso.sharepoint.com/sites/Team/Library/Report.docx",
            "parentReference": { "driveId": "b!drive", "id": "parent" }
        });
        let destination = json!({
            "id": "folder", "name": "Archive", "folder": {}, "eTag": "\"folder1\"",
            "webUrl": "https://contoso.sharepoint.com/sites/Team/Library/Archive",
            "parentReference": { "driveId": "b!drive", "id": "parent" }
        });
        (
            parent,
            serde_json::from_value(source.clone()).unwrap(),
            serde_json::from_value(destination.clone()).unwrap(),
            source,
            destination,
        )
    }

    #[test]
    fn library_copy_requires_fresh_ordinary_direct_children() {
        let (parent, source, destination, s, d) = fixture();
        assert!(
            LibraryCopyPreparation::from_fresh(
                &parent,
                &source,
                &destination,
                s.clone(),
                d.clone()
            )
            .is_ok()
        );
        for (facet, value) in [
            ("file", Value::Null),
            ("folder", json!({})),
            ("package", json!({})),
            ("remoteItem", json!({})),
            ("deleted", json!({})),
            ("root", json!({})),
            ("eTag", json!("\"v2\"")),
            ("size", json!(99)),
            ("name", json!("Other.docx")),
            (
                "parentReference",
                json!({"driveId": "different", "id":"parent"}),
            ),
        ] {
            let mut changed = s.clone();
            changed[facet] = value;
            assert!(
                LibraryCopyPreparation::from_fresh(
                    &parent,
                    &source,
                    &destination,
                    changed,
                    d.clone()
                )
                .is_err(),
                "{facet}"
            );
        }
        for (facet, value) in [
            ("folder", Value::Null),
            ("file", json!({})),
            ("remoteItem", json!({})),
            ("root", json!({})),
            ("eTag", json!("\"folder2\"")),
            (
                "webUrl",
                json!("https://other.sharepoint.com/sites/Team/Archive"),
            ),
            (
                "parentReference",
                json!({"driveId":"b!drive", "id":"elsewhere"}),
            ),
        ] {
            let mut changed = d.clone();
            changed[facet] = value;
            assert!(
                LibraryCopyPreparation::from_fresh(
                    &parent,
                    &source,
                    &destination,
                    s.clone(),
                    changed
                )
                .is_err(),
                "{facet}"
            );
        }
    }

    #[test]
    fn library_copy_monitor_never_treats_acceptance_or_progress_as_success() {
        let (parent, source, dest, s, d) = fixture();
        let prep = LibraryCopyPreparation::from_fresh(&parent, &source, &dest, s, d).unwrap();
        let monitor = "https://contoso.sharepoint.com/sites/Team/_api/v2.1/monitor/4A3407B5-88FC-4504-8B21-0AABD3412717";
        assert!(prep.accepts_monitor_location(202, monitor));
        assert!(!prep.accepts_monitor_location(200, monitor));
        assert_eq!(
            prep.classify_monitor(
                202,
                &json!({"status":"inProgress", "percentageComplete":100})
            ),
            LibraryCopyProgress::Pending
        );
        for status in [200, 202] {
            assert_eq!(prep.classify_monitor(status, &json!({"status":"completed","resourceId":"new-id","resourceLocation":"https://bad.invalid"})), LibraryCopyProgress::VerifyItem("new-id".into()));
        }
        for id in ["", "source", "folder", "parent", "../escape", "id/path"] {
            assert_eq!(
                prep.classify_monitor(200, &json!({"status":"completed","resourceId":id})),
                LibraryCopyProgress::Unconfirmed
            );
        }
        assert_eq!(
            prep.classify_monitor(303, &json!({"status":"completed","resourceId":"new-id"})),
            LibraryCopyProgress::Unconfirmed
        );
        assert_eq!(
            prep.classify_monitor(202, &json!({"percentageComplete":100})),
            LibraryCopyProgress::Unconfirmed
        );
        assert_eq!(
            prep.classify_monitor(
                200,
                &json!({"status":"failed","error":{"code":"nameAlreadyExists"}})
            ),
            LibraryCopyProgress::Conflict
        );
        assert_eq!(
            prep.classify_monitor(
                200,
                &json!({"status":"failed","error":{"message":"secret"}})
            ),
            LibraryCopyProgress::Failed
        );
    }

    #[test]
    fn library_copy_result_requires_exact_distinct_new_file_at_destination() {
        let (parent, source, dest, s, d) = fixture();
        let prep =
            LibraryCopyPreparation::from_fresh(&parent, &source, &dest, s.clone(), d).unwrap();
        let mut result = s;
        result["id"] = json!("new-id");
        result["parentReference"]["id"] = json!("folder");
        result["webUrl"] =
            json!("https://contoso.sharepoint.com/sites/Team/Library/Archive/Report.docx");
        assert!(prep.verifies_result("new-id", result.clone()));
        assert!(!prep.verifies_result("source", result.clone()));
        for (field, val) in [
            ("id", json!("different")),
            ("name", json!("Report 1.docx")),
            ("size", json!(43)),
            ("remoteItem", json!({})),
            ("folder", json!({})),
            (
                "parentReference",
                json!({"driveId":"foreign","id":"folder"}),
            ),
            (
                "parentReference",
                json!({"driveId":"b!drive","id":"parent"}),
            ),
            (
                "webUrl",
                json!("https://other.sharepoint.com/Archive/Report.docx"),
            ),
        ] {
            let mut wrong = result.clone();
            wrong[field] = val;
            assert!(!prep.verifies_result("new-id", wrong), "{field}");
        }
    }
    struct ReadTab(session::TabControl);
    impl session::Transport for ReadTab {
        fn check(&self) -> session::BoxFuture<'_, session::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn open(
            &self,
            app: session::App,
            with_events: bool,
        ) -> session::BoxFuture<'_, session::Result<Option<session::OpenedTab>>> {
            assert_eq!(app, session::App::Teams);
            assert!(!with_events);
            Box::pin(async { Ok(Some((self.0.clone(), None))) })
        }
        fn wake(&self, _app: session::App) -> session::BoxFuture<'_, session::Result<()>> {
            panic!("copy preflight must not reload the app")
        }
        fn diagnose(
            &self,
            _apps: &'static [session::App],
        ) -> session::BoxFuture<'_, session::Result<session::Diagnosis>> {
            panic!("copy preflight must not diagnose a login")
        }
    }

    #[tokio::test]
    async fn library_copy_preflight_reads_only_exact_items_and_honors_cancel() {
        for cancel_after_source in [false, true] {
            let (parent, source, dest, s, d) = fixture();
            let cancelled = AtomicBool::new(false);
            let mut tab = session::TabChannel::new(false);
            let session = session::Session::with_transport(
                std::sync::Arc::new(ReadTab(tab.control.clone())),
                session::SessionConfig {
                    native_http: false,
                    apps: &[session::App::Teams],
                    ..session::SessionConfig::default()
                },
            )
            .await
            .unwrap();
            let graph = Graph::new(session);
            let serve = async {
                let expected = vec![(source.id.clone(), s)]
                    .into_iter()
                    .chain((!cancel_after_source).then_some((dest.id.clone(), d)));
                for (id, body) in expected {
                    let mut command = tab.commands.recv().await.expect("expected read");
                    assert_eq!(command.method, "Runtime.evaluate");
                    let expression = command.params["expression"].as_str().unwrap();
                    let offset = expression.rfind(")({").unwrap() + 2;
                    let payload: Value =
                        serde_json::from_str(&expression[offset..expression.len() - 1]).unwrap();
                    let requests = payload["requests"].as_array().unwrap();
                    assert_eq!(requests.len(), 1);
                    assert_eq!(requests[0]["method"], "GET");
                    assert_eq!(requests[0]["url"], urls::drive_item(&parent.drive_id, &id));
                    assert_eq!(requests[0]["anonymous"], false);
                    assert!(command.begin_dispatch());
                    if cancel_after_source {
                        cancelled.store(true, Ordering::Release);
                    }
                    command.respond(Ok(json!({
                        "result": {"value": {"results": [{"status": 200, "body": body}]}}
                    })));
                }
            };
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::join!(
                    graph.prepare_library_copy(&parent, &source, &dest, &cancelled),
                    serve
                )
            })
            .await
            .expect("copy preflight timed out");
            assert_eq!(result.unwrap().is_none(), cancel_after_source);
            assert!(matches!(
                tab.commands.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
        }
    }
}
