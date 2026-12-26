//! Single-use context for an explicit same-drive copy of one listed file to
//! an ordinary direct child folder. Captures identity only; no upload or
//! preauthenticated URL and no strong engine or token are retained by a prompt.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use graph::{DriveEntry, DriveFolder, Graph, LibraryCopyOutcome};
use session::SessionEpochGuard;

use crate::SyncEngine;
use crate::error::Result;

pub struct LibraryCopyContext {
    engine: Weak<SyncEngine<Graph>>,
    session: SessionEpochGuard,
    channel_id: String,
    team_id: String,
    parent: DriveFolder,
    source: DriveEntry,
    destination: DriveEntry,
}

fn identity_only(entry: &DriveEntry) -> DriveEntry {
    // All mutable checks in Graph use exact ID, name, drive, parent,
    // type, size and eTag; the live read derives a fresh tenant origin.
    DriveEntry {
        drive_id: entry.drive_id.clone(),
        id: entry.id.clone(),
        name: entry.name.clone(),
        size: entry.size,
        child_count: entry.child_count,
        parent_item_id: entry.parent_item_id.clone(),
        e_tag: entry.e_tag.clone(),
        web_url: String::new(),
        download_url: None,
        modified_at: None,
        modified_by: None,
        folder_color: None,
    }
}

impl SyncEngine<Graph> {
    /// Local eligibility and original channel/selection only. No Graph or
    /// SharePoint call. The future UI must pin its visible generation and
    /// active org, obtain explicit consent for the exact target + inherited
    /// destination permissions, and serialize local conflicting operations.
    pub fn library_copy_context(
        self: &Arc<Self>,
        channel_id: &str,
        parent: &DriveFolder,
        source: &DriveEntry,
        destination: &DriveEntry,
    ) -> Result<Option<LibraryCopyContext>> {
        let session = self.remote.session();
        if !session.is_native()
            || session.is_revoked()
            || source.is_folder()
            || !destination.is_folder()
            || source.id == destination.id
            || !source.can_modify_in(parent)
            || !destination.can_modify_in(parent)
        {
            return Ok(None);
        }
        let Some(channel) = self.store.channel(channel_id)? else {
            return Ok(None);
        };
        let Some(session) = session.epoch_guard(session.cache_key()) else {
            return Ok(None);
        };
        Ok(Some(LibraryCopyContext {
            engine: Arc::downgrade(self),
            session,
            channel_id: channel_id.to_owned(),
            team_id: channel.team_id,
            parent: parent.clone(),
            source: identity_only(source),
            destination: identity_only(destination),
        }))
    }
}

impl LibraryCopyContext {
    pub fn is_current(&self) -> bool {
        self.session.is_current() && self.engine.strong_count() > 0
    }

    pub fn source_parent(&self) -> &DriveFolder {
        &self.parent
    }

    pub fn destination_folder(&self) -> DriveFolder {
        self.destination.folder()
    }

    /// Consumes the captured context exactly once. The server may finish an
    /// accepted copy after this caller stops waiting; no retry or deletion.
    pub async fn copy(self, stopped: &AtomicBool) -> Result<LibraryCopyOutcome> {
        if stopped.load(Ordering::Acquire) || !self.is_current() {
            return Ok(LibraryCopyOutcome::NotSubmitted);
        }
        let Some(engine) = self.engine.upgrade() else {
            return Ok(LibraryCopyOutcome::NotSubmitted);
        };
        let Some(channel) = engine.store.channel(&self.channel_id)? else {
            return Ok(LibraryCopyOutcome::NotSubmitted);
        };
        if channel.team_id != self.team_id {
            return Ok(LibraryCopyOutcome::NotSubmitted);
        }
        let key = self.session.expected_key();
        if !self.session.is_current()
            || engine.remote.session().cache_key() != key
            || stopped.load(Ordering::Acquire)
        {
            return Ok(LibraryCopyOutcome::NotSubmitted);
        }
        Ok(engine
            .remote
            .copy_library_file_once(&self.parent, &self.source, &self.destination, key, stopped)
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct NoReads;
    impl session::Transport for NoReads {
        fn check(&self) -> session::BoxFuture<'_, session::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn open(
            &self,
            _: session::App,
            _: bool,
        ) -> session::BoxFuture<'_, session::Result<Option<session::OpenedTab>>> {
            panic!("no remote request before an authorized current copy")
        }
        fn wake(&self, _: session::App) -> session::BoxFuture<'_, session::Result<()>> {
            panic!("no wake")
        }
        fn diagnose(
            &self,
            _: &'static [session::App],
        ) -> session::BoxFuture<'_, session::Result<session::Diagnosis>> {
            panic!("no diagnosis")
        }
    }

    async fn engine(native_http: bool) -> Arc<SyncEngine<Graph>> {
        let session = session::Session::with_transport(
            Arc::new(NoReads),
            session::SessionConfig {
                native_http,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let store = Arc::new(store::Store::open_in_memory().unwrap());
        store
            .upsert_teams(&[
                store::TeamRecord {
                    id: "team".into(),
                    name: "Team".into(),
                },
                store::TeamRecord {
                    id: "other".into(),
                    name: "Other".into(),
                },
            ])
            .unwrap();
        store
            .upsert_channels(&[store::ChannelRecord {
                id: "channel".into(),
                team_id: "team".into(),
                name: "Channel".into(),
                membership_type: Some("standard".into()),
                last_message_at: None,
                unread: false,
            }])
            .unwrap();
        Arc::new(SyncEngine::new(Graph::new(session), store))
    }

    fn items() -> (DriveFolder, DriveEntry, DriveEntry) {
        let parent = DriveFolder {
            drive_id: "b!drive".into(),
            item_id: "parent".into(),
        };
        let source: DriveEntry = serde_json::from_value(json!({
            "id":"source","name":"Report.docx","size":42,"file":{},"eTag":"v1",
            "webUrl":"https://contoso.sharepoint.com/Report.docx",
            "@microsoft.graph.downloadUrl":"https://fake.invalid/private-token",
            "parentReference":{"driveId":"b!drive","id":"parent"}
        }))
        .unwrap();
        let destination: DriveEntry = serde_json::from_value(json!({
            "id":"dest","name":"Archive","folder":{},"eTag":"d1",
            "webUrl":"https://contoso.sharepoint.com/Archive",
            "parentReference":{"driveId":"b!drive","id":"parent"}
        }))
        .unwrap();
        (parent, source, destination)
    }

    #[tokio::test]
    async fn library_copy_context_refuses_page_only_unknown_and_direct_target_mismatch() {
        let (parent, source, destination) = items();
        let page = engine(false).await;
        assert!(
            page.library_copy_context("channel", &parent, &source, &destination)
                .unwrap()
                .is_none()
        );
        let native = engine(true).await;
        assert!(
            native
                .library_copy_context("unknown", &parent, &source, &destination)
                .unwrap()
                .is_none()
        );
        assert!(
            native
                .library_copy_context("channel", &parent, &source, &source)
                .unwrap()
                .is_none()
        );
        let wrong = DriveEntry {
            parent_item_id: Some("other".into()),
            ..destination.clone()
        };
        assert!(
            native
                .library_copy_context("channel", &parent, &source, &wrong)
                .unwrap()
                .is_none()
        );
        let context = native
            .library_copy_context("channel", &parent, &source, &destination)
            .unwrap()
            .unwrap();
        assert_eq!(context.source_parent(), &parent);
        assert_eq!(context.destination_folder(), destination.folder());
        assert!(context.source.web_url.is_empty() && context.source.download_url.is_none());
        assert!(
            context.destination.web_url.is_empty() && context.destination.download_url.is_none()
        );
        assert!(context.is_current());
        native.remote.session().end_token_cooldowns();
        assert!(!context.is_current());
        assert_eq!(
            context.copy(&AtomicBool::new(false)).await.unwrap(),
            LibraryCopyOutcome::NotSubmitted
        );
    }

    #[tokio::test]
    async fn library_copy_context_refuses_stopped_changed_team_and_dropped_engine() {
        let (parent, source, destination) = items();
        let native = engine(true).await;
        let context = native
            .library_copy_context("channel", &parent, &source, &destination)
            .unwrap()
            .unwrap();
        assert_eq!(
            context.copy(&AtomicBool::new(true)).await.unwrap(),
            LibraryCopyOutcome::NotSubmitted
        );
        let context = native
            .library_copy_context("channel", &parent, &source, &destination)
            .unwrap()
            .unwrap();
        let mut channel = native.store.channel("channel").unwrap().unwrap();
        channel.team_id = "other".into();
        native.store.upsert_channels(&[channel]).unwrap();
        assert_eq!(
            context.copy(&AtomicBool::new(false)).await.unwrap(),
            LibraryCopyOutcome::NotSubmitted
        );
        let context = native
            .library_copy_context("channel", &parent, &source, &destination)
            .unwrap()
            .unwrap();
        drop(native);
        assert!(!context.is_current());
        assert_eq!(
            context.copy(&AtomicBool::new(false)).await.unwrap(),
            LibraryCopyOutcome::NotSubmitted
        );
    }
}
