//! Single-use creation context for a new small Office document.
//! The caller must additionally freeze its visible folder/generation and
//! register organization-leave cancellation before invoking this operation.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use graph::{DriveFolder, Graph};
use session::{CreatedSmallLibraryFile, SessionEpochGuard, SmallLibraryCreateError};

use crate::SyncEngine;

/// Captured original channel, folder and native session. No strong engine,
/// credentials or upload capability are retained while a name prompt is open.
pub struct SmallLibraryCreateContext {
    engine: Weak<SyncEngine<Graph>>,
    session: SessionEpochGuard,
    channel_id: String,
    team_id: String,
    folder: DriveFolder,
}

impl SyncEngine<Graph> {
    /// Local eligibility and original identity only; no request is sent.
    /// The caller must use an actually visible ordinary library folder.
    pub fn small_library_create_context(
        self: &Arc<Self>,
        channel_id: &str,
        folder: &DriveFolder,
    ) -> Result<Option<SmallLibraryCreateContext>, SmallLibraryCreateError> {
        let session = self.remote.session();
        if !session.is_native() || session.is_revoked() {
            return Ok(None);
        }
        let Some(channel) = self
            .store
            .channel(channel_id)
            .map_err(|_| SmallLibraryCreateError::Unavailable)?
        else {
            return Ok(None);
        };
        let session = session
            .epoch_guard(session.cache_key())
            .ok_or(SmallLibraryCreateError::Stopped)?;
        Ok(Some(SmallLibraryCreateContext {
            engine: Arc::downgrade(self),
            session,
            channel_id: channel_id.to_owned(),
            team_id: channel.team_id,
            folder: folder.clone(),
        }))
    }
}

impl SmallLibraryCreateContext {
    /// Reject a stale prompt without retaining or opening a new session.
    pub fn is_current(&self) -> bool {
        self.session.is_current() && self.engine.strong_count() > 0
    }

    /// The original folder for refreshing after a confirmed create. This is
    /// identity only; no upload or document link is exposed.
    pub fn folder(&self) -> &DriveFolder {
        &self.folder
    }

    /// Consume the frozen context for exactly one explicit create attempt.
    /// A conflict or uncertain result is not retried by this operation.
    pub async fn create(
        self,
        name: &str,
        bytes: &[u8],
        stopped: &AtomicBool,
    ) -> Result<CreatedSmallLibraryFile, SmallLibraryCreateError> {
        if stopped.load(Ordering::Acquire) || !self.is_current() {
            return Err(SmallLibraryCreateError::Stopped);
        }
        let engine = self
            .engine
            .upgrade()
            .ok_or(SmallLibraryCreateError::Stopped)?;
        let channel = engine
            .store
            .channel(&self.channel_id)
            .map_err(|_| SmallLibraryCreateError::Unavailable)?;
        if !channel.is_some_and(|channel| channel.team_id == self.team_id) {
            return Err(SmallLibraryCreateError::Changed);
        }
        let native_session = engine.remote.session();
        let key = self.session.expected_key();
        if !self.session.is_current()
            || native_session.cache_key() != key
            || stopped.load(Ordering::Acquire)
        {
            return Err(SmallLibraryCreateError::Stopped);
        }
        native_session
            .create_small_library_file_once(
                key,
                &self.folder.drive_id,
                &self.folder.item_id,
                name,
                bytes,
                stopped,
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            panic!("no remote request before an authorized current create")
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

    fn folder() -> DriveFolder {
        DriveFolder {
            drive_id: "b!drive".into(),
            item_id: "folder".into(),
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

    #[tokio::test]
    async fn small_create_context_refuses_page_only_unknown_and_replaced_session() {
        let page_only = engine(false).await;
        assert!(
            page_only
                .small_library_create_context("channel", &folder())
                .unwrap()
                .is_none()
        );
        let native = engine(true).await;
        assert!(
            native
                .small_library_create_context("unknown", &folder())
                .unwrap()
                .is_none()
        );
        let context = native
            .small_library_create_context("channel", &folder())
            .unwrap()
            .unwrap();
        assert_eq!(context.folder(), &folder());
        assert!(context.is_current());
        native.remote.session().end_token_cooldowns();
        assert!(!context.is_current());
        assert_eq!(
            context
                .create("New.docx", b"PK\x03\x04synthetic", &AtomicBool::new(false))
                .await,
            Err(SmallLibraryCreateError::Stopped)
        );
    }

    #[tokio::test]
    async fn small_create_context_refuses_cancelled_moved_and_dropped_engine() {
        let native = engine(true).await;
        let context = native
            .small_library_create_context("channel", &folder())
            .unwrap()
            .unwrap();
        assert_eq!(
            context
                .create("New.docx", b"PK\x03\x04synthetic", &AtomicBool::new(true))
                .await,
            Err(SmallLibraryCreateError::Stopped)
        );
        let context = native
            .small_library_create_context("channel", &folder())
            .unwrap()
            .unwrap();
        let mut channel = native.store.channel("channel").unwrap().unwrap();
        channel.team_id = "other".into();
        native.store.upsert_channels(&[channel]).unwrap();
        assert_eq!(
            context
                .create("New.docx", b"PK\x03\x04synthetic", &AtomicBool::new(false))
                .await,
            Err(SmallLibraryCreateError::Changed)
        );
        let context = native
            .small_library_create_context("channel", &folder())
            .unwrap()
            .unwrap();
        drop(native);
        assert!(!context.is_current());
        assert_eq!(
            context
                .create("New.docx", b"PK\x03\x04synthetic", &AtomicBool::new(false))
                .await,
            Err(SmallLibraryCreateError::Stopped)
        );
    }
}
