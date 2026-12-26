use std::sync::atomic::{AtomicBool, Ordering};

use graph::{
    DriveEntry, DriveFolder, FolderDownloadError, FolderDownloadOperation, LibraryFolderManifest,
    LibraryManifestError, UploadDestination, UploadedFile,
};

use crate::engine::{Conversation, SyncEngine};
use crate::error::{Error, Result};
use crate::remote::Remote;

/// Folder archive failures remain typed without surfacing raw response data.
#[derive(Debug, thiserror::Error)]
pub enum FolderDownloadApiError {
    #[error("folder download is not supported by this transport")]
    Unsupported,
    #[error("folder manifest: {0:?}")]
    Manifest(LibraryManifestError),
    #[error("folder download: {0:?}")]
    Operation(FolderDownloadError),
}

impl<R: Remote> SyncEngine<R> {
    pub fn can_attempt_access_overview(&self) -> bool {
        self.remote.can_attempt_access_overview()
    }
    pub fn access_overview_guard(&self) -> Option<session::SessionEpochGuard> {
        self.remote.access_overview_guard()
    }

    pub async fn library_access_overview(
        &self,
        parent: &DriveFolder,
        listed: &DriveEntry,
        expected_key: (u64, u64),
        cancelled: &AtomicBool,
    ) -> std::result::Result<session::LibraryAccessOverview, session::AccessOverviewError> {
        self.remote
            .library_access_overview(parent, listed, expected_key, cancelled)
            .await
    }

    /// Native preflight is read-only. This guard alone is not authorization
    /// to upload, and the original UI operation must still be current.
    pub fn original_folder_preflight_guard(&self) -> Option<session::SessionEpochGuard> {
        self.remote.original_folder_preflight_guard()
    }

    /// Bind the fixed native reads to the original stored channel/team and
    /// original session key. Do not fetch an unknown conversation, reinterpret
    /// a chat or substitute another library. UI must supply its bound direct
    /// navigation observations, never a generic cloud picker path.
    pub async fn preflight_original_folder_upload(
        &self,
        channel_id: &str,
        expected_team: &str,
        original_root_web_url: &str,
        original: &[session::OriginalFolderIdentity],
        expected_key: (u64, u64),
        cancelled: &AtomicBool,
    ) -> std::result::Result<session::FolderCreateAnchor, session::StrictFolderCreateError> {
        use session::StrictFolderCreateError as E;
        if cancelled.load(Ordering::Acquire) {
            return Err(E::Stopped);
        }
        let guard = self
            .remote
            .original_folder_preflight_guard()
            .ok_or(E::Unsupported)?;
        if guard.expected_key() != expected_key || !guard.is_current() {
            return Err(E::Stopped);
        }
        let check_channel = || match self.resolve_stored(channel_id).map_err(|_| E::Changed)? {
            Conversation::Channel { team_id } if team_id == expected_team => Ok(()),
            _ => Err(E::Changed),
        };
        check_channel()?;
        let request = session::OriginalFolderRequest::new(
            expected_team,
            channel_id,
            original,
            original_root_web_url,
        )?;
        if cancelled.load(Ordering::Acquire) || !guard.is_current() {
            return Err(E::Stopped);
        }
        let anchor = self
            .remote
            .preflight_original_folder_once(expected_key, request, cancelled)
            .await?;
        if cancelled.load(Ordering::Acquire) || !guard.is_current() {
            return Err(E::Stopped);
        }
        check_channel()?;
        if cancelled.load(Ordering::Acquire) || !guard.is_current() {
            return Err(E::Stopped);
        }
        Ok(anchor)
    }

    /// Native availability is only eligibility to attempt, not a promise the
    /// tenant supports direct authenticated Graph content.
    pub fn can_attempt_folder_download(&self) -> bool {
        self.remote.can_attempt_folder_download()
    }

    pub async fn prepare_folder_download(
        &self,
        parent: &DriveFolder,
        listed: &DriveEntry,
        cancelled: &AtomicBool,
    ) -> std::result::Result<Option<LibraryFolderManifest>, FolderDownloadApiError> {
        self.remote
            .prepare_folder_download(parent, listed, cancelled)
            .await
    }

    pub fn folder_download_operation<'a>(
        &'a self,
        manifest: &'a LibraryFolderManifest,
        cancelled: &'a AtomicBool,
    ) -> std::result::Result<FolderDownloadOperation<'a>, FolderDownloadApiError> {
        self.remote.folder_download_operation(manifest, cancelled)
    }

    pub async fn channel_library_root(&self, channel_id: &str) -> Result<DriveEntry> {
        let Conversation::Channel { team_id } = self.resolve(channel_id).await? else {
            return Err(Error::Unsupported("a library for a chat"));
        };
        self.remote.channel_files_root(&team_id, channel_id).await
    }

    pub async fn channel_tab_web_url(
        &self,
        channel_id: &str,
        tab_id: &str,
    ) -> Result<Option<String>> {
        let Conversation::Channel { team_id } = self.resolve(channel_id).await? else {
            return Err(Error::Unsupported("a tab link for a chat"));
        };
        self.remote
            .channel_tab_web_url(&team_id, channel_id, tab_id)
            .await
    }

    pub async fn channel_member_count(&self, channel_id: &str) -> Result<usize> {
        let Conversation::Channel { team_id } = self.resolve(channel_id).await? else {
            return Err(Error::Unsupported("a member count for a chat"));
        };
        self.remote.channel_member_count(&team_id, channel_id).await
    }

    pub async fn team_members(&self, team_id: &str) -> Result<Vec<graph::Member>> {
        let general_channel_id = self
            .store
            .team_thread_id(team_id)?
            .ok_or(Error::Unsupported("a team without its General channel"))?;
        self.remote
            .channel_members(team_id, &general_channel_id)
            .await
    }

    pub async fn library_children(&self, folder: &DriveFolder) -> Result<Vec<DriveEntry>> {
        self.remote.list_library_children(folder).await
    }

    /// The files of the channel's own folder, with the SharePoint folders that are linked to it.
    pub async fn channel_library_children(
        &self,
        channel_id: &str,
        folder: &DriveFolder,
    ) -> Result<Vec<DriveEntry>> {
        let (own, linked) = tokio::join!(
            self.library_children(folder),
            self.linked_folders(channel_id)
        );
        let mut entries = own?;
        for folder in linked {
            if !entries.iter().any(|entry| entry.id == folder.id) {
                entries.push(folder);
            }
        }
        Ok(entries)
    }

    /// Without them the channel's own files still show, so a failure is only logged.
    async fn linked_folders(&self, channel_id: &str) -> Vec<DriveEntry> {
        let Ok(source) = self.folder_source() else {
            return Vec::new();
        };
        let linked = match source.linked_folders(channel_id).await {
            Ok(linked) => linked,
            Err(error) => {
                log::warn!("channel files: linked folders failed: {error}");
                return Vec::new();
            }
        };
        let mut folders = Vec::new();
        for link in linked {
            match self.remote.drive_entry_by_url(&link.web_url).await {
                Ok(mut entry) if entry.is_folder() => {
                    entry.e_tag = None;
                    if !link.title.is_empty() {
                        entry.name = link.title;
                    }
                    folders.push(entry);
                }
                Ok(_) => {}
                Err(error) => log::warn!("channel files: a linked folder did not open: {error}"),
            }
        }
        folders
    }

    /// Retain the owning ordinary workflow lease across view/modal and
    /// multi-item asynchronous handoffs. Actual Graph remotes reserve their
    /// Session family (and home drive family when present); mock remotes
    /// return no authority and cannot activate native folder import.
    pub fn begin_ordinary_file_workflow(&self) -> Result<Vec<session::OrdinaryFileLease>> {
        self.remote.begin_ordinary_file_workflow()
    }

    pub async fn change_library_item(
        &self,
        parent: &DriveFolder,
        entry: &DriveEntry,
        name: Option<&str>,
    ) -> Result<()> {
        self.remote.change_library_item(parent, entry, name).await
    }

    pub async fn delete_library_file_guarded(
        &self,
        parent: &DriveFolder,
        entry: &DriveEntry,
        cancelled: &AtomicBool,
    ) -> Result<bool> {
        self.remote
            .delete_library_file_guarded(parent, entry, cancelled)
            .await
    }

    pub async fn create_library_folder(
        &self,
        parent: &DriveFolder,
        name: &str,
    ) -> Result<DriveEntry> {
        self.remote.create_folder(parent, name).await
    }

    pub async fn upload_to_library(
        &self,
        folder: &DriveFolder,
        file_name: &str,
        bytes: &[u8],
        progress: impl Fn(u8) + Send + Sync,
    ) -> Result<UploadedFile> {
        self.remote
            .upload_file(
                &UploadDestination::Folder(folder.clone()),
                file_name,
                bytes,
                &progress,
            )
            .await
    }
}

// No network is used in this test: each invalid original context must be
// refused before native token acquisition, including unknown channels.
#[cfg(test)]
mod original_folder_tests {
    use super::*;
    use graph::Graph;
    use std::sync::Arc;
    use store::{ChannelRecord, Store, TeamRecord};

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
            panic!("preflight refusal must not open a token tab")
        }
        fn wake(&self, _: session::App) -> session::BoxFuture<'_, session::Result<()>> {
            panic!("preflight refusal must not wake a token tab")
        }
        fn diagnose(
            &self,
            _: &'static [session::App],
        ) -> session::BoxFuture<'_, session::Result<session::Diagnosis>> {
            panic!("preflight refusal must not diagnose a token tab")
        }
    }

    #[tokio::test]
    async fn original_folder_upload_refuses_wrong_team_unknown_channel_and_stale_session_before_io()
    {
        use session::StrictFolderCreateError as E;
        const TEAM: &str = "01234567-89ab-cdef-0123-456789abcdef";
        const CHANNEL: &str = "19:abc_def-123@thread.tacv2";
        const WEB: &str = "https://contoso.sharepoint.com/sites/demo/Shared%20Documents";
        let store = Arc::new(Store::open_in_memory().unwrap());
        store
            .upsert_teams(&[TeamRecord {
                id: TEAM.into(),
                name: "Synthetic".into(),
            }])
            .unwrap();
        store
            .upsert_channels(&[ChannelRecord {
                id: CHANNEL.into(),
                team_id: TEAM.into(),
                name: "General".into(),
                membership_type: None,
                last_message_at: None,
                unread: false,
            }])
            .unwrap();
        let native_session = session::Session::with_transport(
            Arc::new(NoReads),
            session::SessionConfig {
                native_http: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let engine = SyncEngine::new(Graph::new(native_session.clone()), store.clone());
        let key = engine
            .original_folder_preflight_guard()
            .unwrap()
            .expected_key();
        let roots =
            [
                session::OriginalFolderIdentity::new(
                    "b!drive", "folder", "parent", "General", "v1",
                )
                .unwrap(),
            ];
        let cancelled = AtomicBool::new(false);
        for (channel, team, web, expected_key, expected) in [
            (
                CHANNEL,
                "11234567-89ab-cdef-0123-456789abcdef",
                WEB,
                key,
                E::Changed,
            ),
            ("19:unknown@thread.tacv2", TEAM, WEB, key, E::Changed),
            (
                CHANNEL,
                TEAM,
                "https://contoso-my.sharepoint.com/sites/demo",
                key,
                E::Changed,
            ),
            (CHANNEL, TEAM, WEB, (key.0, key.1 + 1), E::Stopped),
        ] {
            let result = engine
                .preflight_original_folder_upload(
                    channel,
                    team,
                    web,
                    &roots,
                    expected_key,
                    &cancelled,
                )
                .await;
            assert!(
                matches!(result, Err(error) if error == expected),
                "{expected}"
            );
        }
        cancelled.store(true, Ordering::Release);
        assert!(matches!(
            engine
                .preflight_original_folder_upload(CHANNEL, TEAM, WEB, &roots, key, &cancelled)
                .await,
            Err(E::Stopped)
        ));
        cancelled.store(false, Ordering::Release);
        let page_session =
            session::Session::with_transport(Arc::new(NoReads), session::SessionConfig::default())
                .await
                .unwrap();
        let page_key = page_session.cache_key();
        let page = SyncEngine::new(Graph::new(page_session), store);
        assert!(page.original_folder_preflight_guard().is_none());
        assert!(matches!(
            page.preflight_original_folder_upload(CHANNEL, TEAM, WEB, &roots, page_key, &cancelled)
                .await,
            Err(E::Unsupported)
        ));
        native_session.revoke();
        assert!(engine.original_folder_preflight_guard().is_none());
    }
}
