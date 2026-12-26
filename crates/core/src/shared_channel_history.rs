//! Explicit channel history for Shared. No UI invokes this preparation yet.
//! The private cursor never advances the regular Posts synchronization state.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use graph::Graph;
use session::{ChannelHistoryCursor, ChannelHistoryError, SessionEpochGuard};

use crate::engine::{SyncEngine, thread_records};
use crate::events::CoreEvent;

const MAX_PAGES: usize = 10;
const MAX_RECORDS: usize = 5000;
const MAX_AGE: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SharedChannelHistoryError {
    #[error("channel history request is busy")]
    Busy,
    #[error("channel history context changed")]
    Stale,
    #[error("channel history limit reached")]
    Limit,
    #[error("no further verified channel history page")]
    End,
    #[error("channel history is unavailable")]
    Unavailable,
    #[error(transparent)]
    Transport(#[from] ChannelHistoryError),
}

/// Counts only actual additions to the original account's cache, not all
/// fetched rows. Neither exhaustion nor these counts promise complete history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SharedChannelHistoryProgress {
    pub inserted: usize,
    pub pages_read: usize,
    pub can_continue: bool,
    pub replies_partial: bool,
    pub limit_reached: bool,
}

struct Pages {
    next: Option<ChannelHistoryCursor>,
    seen: Vec<ChannelHistoryCursor>,
    records: usize,
    replies_partial: bool,
}

impl Pages {
    fn new(cursor: ChannelHistoryCursor) -> Self {
        Self {
            next: Some(cursor),
            seen: Vec::new(),
            records: 0,
            replies_partial: false,
        }
    }

    fn validate(
        &self,
        next: Option<&ChannelHistoryCursor>,
        records: usize,
    ) -> Result<(), SharedChannelHistoryError> {
        let current = self.next.as_ref().ok_or(SharedChannelHistoryError::End)?;
        if self.seen.len() >= MAX_PAGES || records > MAX_RECORDS.saturating_sub(self.records) {
            return Err(SharedChannelHistoryError::Limit);
        }
        if next.is_some_and(|next| {
            current.equivalent_position(next)
                || self.seen.iter().any(|seen| seen.equivalent_position(next))
        }) {
            return Err(ChannelHistoryError::InvalidCursor.into());
        }
        Ok(())
    }

    /// Called only after the account-local transaction committed.
    fn commit(
        &mut self,
        next: Option<ChannelHistoryCursor>,
        records: usize,
        inserted: usize,
        replies_partial: bool,
    ) -> SharedChannelHistoryProgress {
        self.seen
            .push(self.next.take().expect("validated current history page"));
        self.records += records;
        self.replies_partial |= replies_partial;
        let limit_reached =
            next.is_some() && (self.seen.len() == MAX_PAGES || self.records == MAX_RECORDS);
        self.next = if limit_reached { None } else { next };
        SharedChannelHistoryProgress {
            inserted,
            pages_read: self.seen.len(),
            can_continue: self.next.is_some(),
            replies_partial: self.replies_partial,
            limit_reached,
        }
    }
}

/// A non-cloneable, opaque plan for one original channel and session. The
/// caller must cancel it when the active Shared view or organization changes.
/// Private cursors are not exposed through Debug, errors, or progress values.
pub struct SharedChannelHistoryPlan {
    engine: Weak<SyncEngine<Graph>>,
    session_guard: SessionEpochGuard,
    expected_key: (u64, u64),
    team_id: String,
    channel_id: String,
    normal_cursor: String,
    normal_oldest: Option<DateTime<Utc>>,
    started: Instant,
    pages: Pages,
}

impl SyncEngine<Graph> {
    /// Initialize only from a known stored channel continuation. Does not
    /// discover unknown chats, bootstrap, request newer history, or use a
    /// browser transport. The visible UI must additionally require work mode.
    pub fn shared_channel_history_plan(
        self: &Arc<Self>,
        channel_id: &str,
    ) -> Result<Option<SharedChannelHistoryPlan>, SharedChannelHistoryError> {
        let session = self.remote.session();
        if !session.is_native() || session.is_revoked() {
            return Ok(None);
        }
        let Some(channel) = self
            .store
            .channel(channel_id)
            .map_err(|_| SharedChannelHistoryError::Unavailable)?
        else {
            return Ok(None);
        };
        let Some(state) = self
            .store
            .sync_state(channel_id)
            .map_err(|_| SharedChannelHistoryError::Unavailable)?
        else {
            return Ok(None);
        };
        let Some(normal_cursor) = state.older_cursor.filter(|_| state.has_more) else {
            return Ok(None);
        };
        let cursor = ChannelHistoryCursor::parse(&channel.team_id, channel_id, &normal_cursor)?;
        let expected_key = session.cache_key();
        let session_guard = session
            .epoch_guard(expected_key)
            .ok_or(SharedChannelHistoryError::Stale)?;
        Ok(Some(SharedChannelHistoryPlan {
            engine: Arc::downgrade(self),
            session_guard,
            expected_key,
            team_id: channel.team_id,
            channel_id: channel_id.to_owned(),
            normal_cursor,
            normal_oldest: state.oldest_loaded,
            started: Instant::now(),
            pages: Pages::new(cursor),
        }))
    }
}

impl SharedChannelHistoryPlan {
    pub fn can_continue(&self) -> bool {
        self.pages.next.is_some()
            && self.session_guard.is_current()
            && self.started.elapsed() < MAX_AGE
            && self.engine.strong_count() > 0
    }

    fn current(&self, stopped: &AtomicBool) -> bool {
        !stopped.load(Ordering::Acquire)
            && self.session_guard.is_current()
            && self.started.elapsed() < MAX_AGE
    }

    fn normal_context_matches(
        &self,
        engine: &SyncEngine<Graph>,
    ) -> Result<bool, SharedChannelHistoryError> {
        let channel = engine
            .store
            .channel(&self.channel_id)
            .map_err(|_| SharedChannelHistoryError::Unavailable)?;
        let state = engine
            .store
            .sync_state(&self.channel_id)
            .map_err(|_| SharedChannelHistoryError::Unavailable)?;
        Ok(
            channel.is_some_and(|channel| channel.team_id == self.team_id)
                && state.is_some_and(|state| {
                    state.has_more
                        && state.older_cursor.as_deref() == Some(self.normal_cursor.as_str())
                        && state.oldest_loaded == self.normal_oldest
                }),
        )
    }

    /// One user click reads at most one checked page, and can never move the
    /// ordinary history cursor or overwrite a cached row. No automatic retry.
    pub async fn load_next(
        &mut self,
        stopped: &AtomicBool,
    ) -> Result<SharedChannelHistoryProgress, SharedChannelHistoryError> {
        if !self.current(stopped) {
            return Err(SharedChannelHistoryError::Stale);
        }
        let engine = self
            .engine
            .upgrade()
            .ok_or(SharedChannelHistoryError::Stale)?;
        let claim = engine.older_channel_claim(&self.channel_id);
        let _claim = claim
            .try_lock()
            .map_err(|_| SharedChannelHistoryError::Busy)?;
        if !self.current(stopped) || !self.normal_context_matches(&engine)? {
            return Err(SharedChannelHistoryError::Stale);
        }
        let cursor = self
            .pages
            .next
            .as_ref()
            .ok_or(SharedChannelHistoryError::End)?;
        let page = engine
            .remote
            .channel_history_page_once(
                self.expected_key,
                &self.team_id,
                &self.channel_id,
                cursor.as_str(),
                stopped,
            )
            .await?;
        if !self.current(stopped) {
            return Err(SharedChannelHistoryError::Stale);
        }
        let records = thread_records(&self.channel_id, &page.items);
        if let Err(error) = self
            .pages
            .validate(page.next_cursor.as_ref(), records.len())
        {
            self.pages.next = None;
            return Err(error);
        }
        let inserted = engine
            .store
            .insert_shared_channel_history_if_current(
                &self.team_id,
                &self.channel_id,
                &self.normal_cursor,
                self.normal_oldest,
                &records,
                || self.current(stopped),
            )
            .map_err(|_| SharedChannelHistoryError::Unavailable)?
            .ok_or(SharedChannelHistoryError::Stale)?;
        // The cache transaction is authoritative even if the view is
        // cancelled just after commit. Its caller can suppress stale UI.
        let progress = self.pages.commit(
            page.next_cursor,
            records.len(),
            inserted,
            page.replies_partial,
        );
        if inserted > 0 {
            let _ = engine.events.send(CoreEvent::MessagesChanged {
                conversation_id: self.channel_id.clone(),
            });
        }
        Ok(progress)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor(query: &str) -> ChannelHistoryCursor {
        ChannelHistoryCursor::parse(
            "team",
            "channel",
            &format!(
                "https://graph.microsoft.com/v1.0/teams/team/channels/channel/messages?{query}"
            ),
        )
        .unwrap()
    }

    #[test]
    fn private_shared_history_cursor_rejects_long_cycles_and_keeps_empty_progress() {
        let mut pages = Pages::new(cursor("$skiptoken=first"));
        let second = cursor("$skiptoken=second");
        pages.validate(Some(&second), 1).unwrap();
        let progress = pages.commit(Some(second), 1, 0, true);
        assert!(progress.can_continue && progress.replies_partial);
        assert_eq!(progress.inserted, 0);
        let third = cursor("$skiptoken=third");
        pages.validate(Some(&third), 0).unwrap();
        let progress = pages.commit(Some(third), 0, 0, false);
        assert_eq!(progress.pages_read, 2);
        let encoded_first = cursor("%24skiptoken=%66irst");
        assert_eq!(
            pages.validate(Some(&encoded_first), 0),
            Err(ChannelHistoryError::InvalidCursor.into())
        );
        assert!(pages.next.is_some());
        pages.validate(None, 0).unwrap();
        let progress = pages.commit(None, 0, 0, false);
        assert!(!progress.can_continue && progress.replies_partial && !progress.limit_reached);
    }

    #[test]
    fn private_shared_history_cursor_limits_pages_and_records() {
        let mut pages = Pages::new(cursor("$skip=0"));
        for i in 1..=MAX_PAGES {
            let next = cursor(&format!("$skip={i}"));
            pages.validate(Some(&next), 0).unwrap();
            let progress = pages.commit(Some(next), 0, 0, false);
            assert_eq!(progress.can_continue, i < MAX_PAGES);
            assert_eq!(progress.limit_reached, i == MAX_PAGES);
        }
        let mut pages = Pages::new(cursor("$skip=0"));
        assert_eq!(
            pages.validate(None, MAX_RECORDS + 1),
            Err(SharedChannelHistoryError::Limit)
        );
        let next = cursor("$skip=1");
        pages.validate(Some(&next), MAX_RECORDS).unwrap();
        let progress = pages.commit(Some(next), MAX_RECORDS, 5, false);
        assert!(!progress.can_continue && progress.limit_reached);
    }
}
