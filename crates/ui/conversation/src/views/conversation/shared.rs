use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

use chrono::{Local, Offset as _};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::*;
use state::download_actions::{folder_archive_error_message, try_folder_archive_permit};
use state::folder_archive::{FolderArchiveError, PreparedFolderArchive};
use store::ChannelTabRecord;
use teams_core::{
    AccessLink, AccessLinkScope, AccessLinkType, AccessOrigin, AccessOverviewError,
    AccessPermission, AccessPrincipal, AccessPrincipalKind, AccessRole, DriveEntry, DriveFolder,
    LibraryAccessOverview, SharedChannelHistoryError, SharedChannelHistoryPlan,
    SharedChannelHistoryProgress,
};

use super::ConversationView;
use crate::active_locale::localized_input;
use crate::app_state::Selection;
use crate::backend::Engine;
use crate::channel_files::{
    Crumb, DownloadSource, INITIAL_SHARED_CACHE_LIMIT, LibraryPath, LibrarySort,
    MAX_SHARED_CACHE_LIMIT, MessageFilter, SHARED_CACHE_STEP, SharedCacheWindow, SharedContent,
    SharedItem, SharedResultPage, file_card, library_file, library_name_matches,
    shared_cache_window, shared_result_page, sorted_entries, visible_library_indices,
};
use crate::downloads::{self, DownloadKey, MAX_BULK_DOWNLOAD_FILES};
use crate::i18n::{tr, tr_with};
use crate::notice::short_error;
use crate::runtime;
use crate::sidebar_model::ChannelKind;
use crate::views::attachment_tray::{display_name, read_attachment};
use crate::views::channel_tabs::{
    ChannelPane, FOLDED_TABS_WIDTH, TabAction, TabBarActions, fallback_tab_link, render_tab_bar,
    tab_action,
};
use crate::views::shared_tab::{
    AccessOverviewView, LibraryView, Listing, MessageItemAction, MessagesView, SharedCommand,
    SharedRun, SharedScope, render_access_overview, render_library, render_messages,
};

const LIBRARY_KEY: &str = "library";
const NEW_FOLDER_PLACEHOLDER: &str = "conversation.shared.folder_name";

struct BulkDeleteCancellation {
    flag: Arc<AtomicBool>,
    engine: Weak<Engine>,
}

impl Drop for BulkDeleteCancellation {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::Release);
    }
}

enum AccessPanelState {
    Loading,
    Ready(LibraryAccessOverview),
    Failed(String),
}
struct AccessPanel {
    context: FolderArchiveContext,
    cancelled: Arc<AtomicBool>,
    session_guard: Option<teams_core::SessionEpochGuard>,
    state: AccessPanelState,
}
impl Drop for AccessPanel {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

#[derive(Clone)]
struct FolderArchiveContext {
    conversation: String,
    folder: DriveFolder,
    entry: DriveEntry,
    index: usize,
    generation: u64,
    org_epoch: usize,
    demo: bool,
    engine: Option<Weak<Engine>>,
}

struct PendingFolderArchive {
    flag: Arc<AtomicBool>,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    preparation: Option<tokio::task::AbortHandle>,
}

impl Drop for PendingFolderArchive {
    fn drop(&mut self) {
        // A confirmed handoff takes the permit and is owned by AppState
        // instead. Before that point, abandoning this view stops read-only
        // preparation and releases the global permit immediately.
        if self.permit.is_some() {
            self.flag.store(true, Ordering::Release);
            if let Some(preparation) = &self.preparation {
                preparation.abort();
            }
        }
    }
}

#[derive(Clone)]
struct BulkDeletePlan {
    conversation: String,
    folder: DriveFolder,
    generation: u64,
    org_epoch: usize,
    files: Vec<DriveEntry>,
    demo: bool,
    engine: Option<Weak<Engine>>,
}

#[derive(Clone)]
struct RemoteHistoryContext {
    conversation: String,
    org_epoch: usize,
    engine: Weak<Engine>,
    store: Weak<store::Store>,
    session: teams_core::SessionEpochGuard,
}

struct PendingRemoteHistory {
    flag: Arc<AtomicBool>,
    abort: Option<tokio::task::AbortHandle>,
}

impl Drop for PendingRemoteHistory {
    fn drop(&mut self) {
        if let Some(abort) = self.abort.take() {
            self.flag.store(true, Ordering::Release);
            abort.abort();
        }
    }
}

enum RemoteHistoryStatus {
    Progress(SharedChannelHistoryProgress),
    Failed(SharedChannelHistoryError),
}

#[derive(Default)]
struct RemoteHistory {
    available: bool,
    context: Option<RemoteHistoryContext>,
    plan: Option<SharedChannelHistoryPlan>,
    pending: Option<PendingRemoteHistory>,
    status: Option<RemoteHistoryStatus>,
}

impl RemoteHistory {
    fn owns(&self, flag: &Arc<AtomicBool>) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.flag, flag))
    }

    fn finish(&mut self, flag: &Arc<AtomicBool>) -> bool {
        if !self.owns(flag) || flag.load(Ordering::Acquire) {
            return false;
        }
        let mut pending = self.pending.take().expect("owned remote history read");
        // The task has completed; releasing its ownership is not cancellation.
        pending.abort.take();
        true
    }

    fn can_start(&self) -> bool {
        self.pending.is_none()
            && (self
                .plan
                .as_ref()
                .is_some_and(SharedChannelHistoryPlan::can_continue)
                || (self.context.is_none() && self.available))
    }

    fn status_text(&self) -> Option<String> {
        if self.pending.is_some() {
            return Some(tr("shared_tab.remote_history_loading"));
        }
        match self.status.as_ref()? {
            RemoteHistoryStatus::Progress(progress) => {
                let mut status = tr_with(
                    "shared_tab.remote_history_progress",
                    &[
                        ("count", &progress.inserted.to_string()),
                        ("pages", &progress.pages_read.to_string()),
                    ],
                );
                if progress.replies_partial {
                    status.push(' ');
                    status.push_str(&tr("shared_tab.remote_history_partial"));
                }
                if progress.limit_reached {
                    status.push(' ');
                    status.push_str(&tr("shared_tab.remote_history_limit"));
                } else if !progress.can_continue {
                    status.push(' ');
                    status.push_str(&tr("shared_tab.remote_history_end"));
                } else if !self.can_start() {
                    status.push(' ');
                    status.push_str(&tr("shared_tab.remote_history_stale"));
                }
                Some(status)
            }
            RemoteHistoryStatus::Failed(error) => {
                use session::ChannelHistoryError;
                let key = match error {
                    SharedChannelHistoryError::Busy => "shared_tab.remote_history_busy",
                    SharedChannelHistoryError::Stale
                    | SharedChannelHistoryError::Transport(ChannelHistoryError::Stopped) => {
                        "shared_tab.remote_history_stale"
                    }
                    SharedChannelHistoryError::Limit
                    | SharedChannelHistoryError::Transport(ChannelHistoryError::Limit) => {
                        "shared_tab.remote_history_limit"
                    }
                    SharedChannelHistoryError::End => "shared_tab.remote_history_end",
                    SharedChannelHistoryError::Transport(ChannelHistoryError::Unauthorized) => {
                        "shared_tab.remote_history_reconnect"
                    }
                    _ => "shared_tab.remote_history_unavailable",
                };
                Some(tr(key))
            }
        }
    }
}

/// Local Shared scan and a separately owned explicit remote continuation.
/// A pending read is owned by a unique marker and
/// cannot publish into another selection/organization. The last successful
/// window remains usable while a larger read is running or after a failure.
struct MessageCache {
    context: Option<(String, usize)>,
    store: Option<Weak<store::Store>>,
    limit: usize,
    scanned: usize,
    more: bool,
    failed: bool,
    pending: Option<Arc<()>>,
    dirty: bool,
    page: usize,
    expanded_items: Option<Vec<SharedItem>>,
    failed_limit: Option<usize>,
    remote: RemoteHistory,
}

impl Default for MessageCache {
    fn default() -> Self {
        Self {
            context: None,
            store: None,
            limit: INITIAL_SHARED_CACHE_LIMIT,
            scanned: 0,
            more: false,
            failed: false,
            pending: None,
            dirty: false,
            page: 0,
            expanded_items: None,
            failed_limit: None,
            remote: RemoteHistory::default(),
        }
    }
}

impl MessageCache {
    fn matches_store(&self, store: &Arc<store::Store>) -> bool {
        self.store
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|previous| Arc::ptr_eq(&previous, store))
    }

    fn invalidate_pending(&mut self) {
        self.pending = None;
        self.dirty = false;
    }

    fn expandable(&self) -> bool {
        self.more
            && self.limit < MAX_SHARED_CACHE_LIMIT
            && self.pending.is_none()
            && self.remote.pending.is_none()
    }
}

pub(super) struct SharedState {
    scope: SharedScope,
    filter: MessageFilter,
    query: String,
    sort: LibrarySort,
    search: Option<(Entity<InputState>, Subscription)>,
    path: Option<LibraryPath>,
    listing: Listing,
    selected: BTreeSet<usize>,
    generation: u64,
    new_folder_open: bool,
    rename_entry: Option<DriveEntry>,
    mutation_running: Option<u64>,
    bulk_delete_cancel: Option<BulkDeleteCancellation>,
    pending_folder_archive: Option<PendingFolderArchive>,
    access_overview: Option<AccessPanel>,
    bulk_delete_progress: Option<(usize, usize)>,
    uploads_running: usize,
    creations_running: usize,
    pub(super) items: Vec<SharedItem>,
    message_generation: u64,
    initial_generation: u64,
    message_cache: MessageCache,
    listed_at: Option<Instant>,
}

impl Default for SharedState {
    fn default() -> Self {
        SharedState {
            scope: SharedScope::Library,
            filter: MessageFilter::All,
            query: String::new(),
            sort: LibrarySort::default(),
            search: None,
            path: None,
            listing: Listing::Loading,
            selected: BTreeSet::new(),
            generation: 0,
            new_folder_open: false,
            rename_entry: None,
            mutation_running: None,
            bulk_delete_cancel: None,
            pending_folder_archive: None,
            access_overview: None,
            bulk_delete_progress: None,
            uploads_running: 0,
            creations_running: 0,
            items: Vec::new(),
            message_generation: 0,
            initial_generation: 0,
            message_cache: MessageCache::default(),
            listed_at: None,
        }
    }
}

impl SharedState {
    fn invalidate_library_generation(&mut self) {
        self.pending_folder_archive = None;
        self.access_overview = None;
        self.generation += 1;
    }

    fn owns_folder_archive(&self, flag: &Arc<AtomicBool>) -> bool {
        self.pending_folder_archive
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.flag, flag))
    }

    fn cancel_folder_archive_preparation(&mut self, flag: &Arc<AtomicBool>) {
        if self.owns_folder_archive(flag) {
            self.pending_folder_archive = None;
        }
    }

    fn take_folder_archive_permit(
        &mut self,
        flag: &Arc<AtomicBool>,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        if !self.owns_folder_archive(flag) || flag.load(Ordering::Acquire) {
            return None;
        }
        let mut pending = self.pending_folder_archive.take()?;
        pending.permit.take()
    }

    pub(super) fn cancel_bulk_delete(&mut self) {
        self.bulk_delete_cancel = None;
        self.access_overview = None;
        self.bulk_delete_progress = None;
    }

    pub(super) fn cancel_remote_message_history(&mut self) {
        self.message_cache.remote = RemoteHistory::default();
    }

    pub(super) fn cover_bulk_delete_context(&mut self) {
        self.cancel_remote_message_history();
        self.message_cache.invalidate_pending();
        self.message_generation += 1;
        self.initial_generation += 1;
        self.cancel_bulk_delete();
        // An open confirmation may predate the cover even if no batch is
        // running yet. Invalidate its generation without stranding a load.
        if matches!(&self.listing, Listing::Ready(_)) {
            self.invalidate_library_generation();
        }
    }

    fn clear_edit(&mut self) {
        self.new_folder_open = false;
        self.rename_entry = None;
    }

    fn return_from_changed_folder(&mut self, changed: &DriveFolder) -> bool {
        let Some(path) = self.path.as_mut() else {
            return false;
        };
        let Some(index) = path
            .crumbs()
            .iter()
            .position(|crumb| &crumb.folder == changed)
        else {
            return false;
        };
        if index == 0 {
            self.path = None;
        } else {
            path.go_to(index - 1);
        }
        true
    }

    /// Complete only the mutation that owns this marker. A pending root load
    /// may contain pre-mutation data even though the path has not resolved yet.
    fn finish_mutation(
        &mut self,
        operation: u64,
        parent: &DriveFolder,
        changed_folder: Option<&DriveFolder>,
    ) -> bool {
        if self.mutation_running != Some(operation) {
            return false;
        }
        self.mutation_running = None;
        let inside_changed_folder =
            changed_folder.is_some_and(|changed| self.return_from_changed_folder(changed));
        // A background library reload must not discard a filter in Messages.
        if inside_changed_folder && self.scope == SharedScope::Library {
            self.close_search();
        }
        inside_changed_folder
            || self
                .path
                .as_ref()
                .is_none_or(|path| path.current() == parent)
    }

    /// Complete the batch even if the Shared pane is not currently visible.
    /// A matching cached folder (including a different channel alias) needs a
    /// reload; an unresolved root load may contain pre-deletion data.
    fn finish_bulk_delete(&mut self, operation: u64, parent: &DriveFolder) -> bool {
        if self.mutation_running != Some(operation) {
            return false;
        }
        self.cancel_bulk_delete();
        self.mutation_running = None;
        self.path
            .as_ref()
            .is_none_or(|path| path.current() == parent)
    }

    fn visible_indices(&self) -> Vec<usize> {
        match &self.listing {
            Listing::Ready(entries) => visible_library_indices(entries, &self.query, self.sort),
            _ => Vec::new(),
        }
    }

    fn set_query(&mut self, query: String) {
        if query == self.query {
            return;
        }
        self.cancel_bulk_delete();
        self.query = query;
        self.message_cache.page = 0;
        self.message_generation += 1;
        self.selected.clear();
        self.clear_edit();
        // Never invalidate a pending listing just for a local presentation change.
        if matches!(&self.listing, Listing::Ready(_)) {
            self.invalidate_library_generation();
        }
    }

    fn close_search(&mut self) {
        self.search = None;
        // Closing the search only broadens the current listing. Keep a draft
        // in the separate name input; navigation and scope changes clear it.
        if !self.query.is_empty() {
            self.cancel_bulk_delete();
            self.query.clear();
            self.message_cache.page = 0;
            self.message_generation += 1;
            self.selected.clear();
            if matches!(&self.listing, Listing::Ready(_)) {
                self.invalidate_library_generation();
            }
        }
    }

    fn set_sort(&mut self, sort: LibrarySort) {
        if self.sort == sort {
            return;
        }
        self.cancel_bulk_delete();
        self.sort = sort;
        self.clear_edit();
        if matches!(&self.listing, Listing::Ready(_)) {
            self.invalidate_library_generation();
        }
    }

    fn set_items(&mut self, items: Vec<SharedItem>) {
        if self.items != items {
            self.items = items;
            self.initial_generation += 1;
            if self.message_cache.expanded_items.is_none() {
                self.message_cache.page = 0;
                self.message_generation += 1;
            }
        }
    }

    fn set_filter(&mut self, filter: MessageFilter) {
        if self.filter != filter {
            self.filter = filter;
            self.message_cache.page = 0;
            self.message_generation += 1;
        }
    }

    fn set_cache_window(&mut self, window: SharedCacheWindow) {
        let changed = self.message_cache.limit != window.scan_limit
            || self.message_cache.scanned != window.scanned_messages
            || self.message_cache.more != window.has_more_cached;
        self.message_cache.limit = window.scan_limit;
        self.message_cache.scanned = window.scanned_messages;
        self.message_cache.more = window.has_more_cached;
        self.message_cache.failed = false;
        self.message_cache.failed_limit = None;
        if window.scan_limit == INITIAL_SHARED_CACHE_LIMIT {
            self.message_cache.expanded_items = None;
            self.set_items(window.items);
        } else if self.message_cache.expanded_items.as_ref() != Some(&window.items) {
            self.message_cache.expanded_items = Some(window.items);
            self.message_cache.page = 0;
            self.message_generation += 1;
        }
        if changed {
            self.message_generation += 1;
        }
    }

    fn initial_item(&self, index: usize, generation: u64) -> Option<&SharedItem> {
        (generation == self.initial_generation)
            .then(|| self.items.get(index))
            .flatten()
    }

    fn message_items(&self) -> &[SharedItem] {
        self.message_cache
            .expanded_items
            .as_deref()
            .unwrap_or(&self.items)
    }

    fn message_page(&self) -> SharedResultPage {
        let now = Local::now();
        shared_result_page(
            self.message_items(),
            self.filter,
            &self.query,
            now.date_naive(),
            now.offset().fix(),
            self.message_cache.page,
        )
    }

    fn visible_message_item(&self, index: usize, generation: u64) -> Option<&SharedItem> {
        let item = self.message_item(index, generation)?;
        self.message_page()
            .groups
            .iter()
            .any(|(_, members)| members.contains(&index))
            .then_some(item)
    }

    fn message_item(&self, index: usize, generation: u64) -> Option<&SharedItem> {
        if self.scope != SharedScope::Messages || generation != self.message_generation {
            return None;
        }
        self.message_items()
            .get(index)
            .filter(|item| item.matches_query(self.filter, &self.query))
    }

    fn listed_entry(&self, index: usize, generation: u64) -> Option<&DriveEntry> {
        if generation != self.generation {
            return None;
        }
        let Listing::Ready(entries) = &self.listing else {
            return None;
        };
        entries
            .get(index)
            .filter(|entry| library_name_matches(entry, &self.query))
    }

    fn mutable_entry(&self, index: usize, generation: u64) -> Option<DriveEntry> {
        if generation != self.generation
            || self.mutation_running.is_some()
            || self.uploads_running > 0
            || self.creations_running > 0
        {
            return None;
        }
        let Listing::Ready(entries) = &self.listing else {
            return None;
        };
        let entry = entries.get(index)?;
        let parent = self.path.as_ref()?.current();
        (library_name_matches(entry, &self.query) && entry.can_modify_in(parent))
            .then(|| entry.clone())
    }

    fn select_file(&mut self, index: usize, checked: bool) {
        self.cancel_bulk_delete();
        let Listing::Ready(entries) = &self.listing else {
            return;
        };
        if checked
            && entries
                .get(index)
                .is_some_and(|entry| !entry.is_folder() && library_name_matches(entry, &self.query))
        {
            self.selected.insert(index);
        } else {
            self.selected.remove(&index);
        }
    }

    fn select_all_files(&mut self, checked: bool) {
        self.cancel_bulk_delete();
        self.selected.clear();
        if checked && let Listing::Ready(entries) = &self.listing {
            self.selected = self
                .visible_indices()
                .into_iter()
                .filter(|&index| !entries[index].is_folder())
                .collect();
        }
    }

    pub(super) fn entry_at(&self, web_url: &str) -> Option<&DriveEntry> {
        match &self.listing {
            Listing::Ready(entries) => entries.iter().find(|entry| entry.web_url == web_url),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn listing(entries: Vec<DriveEntry>) -> Self {
        SharedState {
            listing: Listing::Ready(entries),
            ..Default::default()
        }
    }

    fn selected_files(&self, generation: u64) -> Option<Vec<DriveEntry>> {
        if self.selected.is_empty() || self.selected.len() > MAX_BULK_DOWNLOAD_FILES {
            return None;
        }
        let parent = self.path.as_ref()?.current();
        let mut identities = HashSet::new();
        let mut urls = HashSet::new();
        let mut files = Vec::with_capacity(self.selected.len());
        for index in self
            .visible_indices()
            .into_iter()
            .filter(|index| self.selected.contains(index))
        {
            let entry = self.listed_entry(index, generation)?;
            // This batch is files-only in the currently listed folder, not a
            // recursive or cross-drive download. Fail rather than pick the wrong item.
            if entry.is_folder()
                || entry.drive_id != parent.drive_id
                || entry.parent_item_id.as_deref() != Some(parent.item_id.as_str())
                || entry.drive_id.is_empty()
                || entry.id.is_empty()
                || entry.web_url.trim().is_empty()
                || !identities.insert((entry.drive_id.clone(), entry.id.clone()))
                || !urls.insert(entry.web_url.clone())
            {
                return None;
            }
            files.push(entry.clone());
        }
        (files.len() == self.selected.len()).then_some(files)
    }

    fn selected_mutable_files(&self, generation: u64) -> Option<Vec<DriveEntry>> {
        if self.selected.is_empty() || self.selected.len() > MAX_BULK_DOWNLOAD_FILES {
            return None;
        }
        let mut identities = HashSet::new();
        let mut files = Vec::with_capacity(self.selected.len());
        for index in &self.selected {
            let entry = self.mutable_entry(*index, generation)?;
            if entry.is_folder() || !identities.insert((entry.drive_id.clone(), entry.id.clone())) {
                return None;
            }
            files.push(entry);
        }
        Some(files)
    }

    fn selected_links(&self) -> Option<String> {
        let Listing::Ready(entries) = &self.listing else {
            return None;
        };
        let links = self
            .visible_indices()
            .into_iter()
            .filter(|index| self.selected.contains(index))
            .map(|index| {
                let url = entries.get(index)?.web_url.trim();
                (!url.is_empty()).then_some(url)
            })
            .collect::<Option<Vec<_>>>()?;
        (!links.is_empty()).then(|| links.join("\n"))
    }
}

impl ConversationView {
    pub(super) fn channel_id(&self) -> Option<String> {
        match &self.current.as_ref()?.selection {
            Selection::Channel(channel_id) => Some(channel_id.clone()),
            Selection::Chat(_) => None,
        }
    }

    pub(super) fn shared_active(&self) -> bool {
        self.pane == ChannelPane::Shared && (self.in_feed() || self.in_chat())
    }

    pub(super) fn in_chat(&self) -> bool {
        !self.draft_active
            && self
                .current
                .as_ref()
                .is_some_and(|current| matches!(current.selection, Selection::Chat(_)))
    }

    pub(super) fn reset_channel_tabs(&mut self, cx: &mut Context<Self>) {
        self.pane = ChannelPane::Posts;
        self.tab_links.clear();
        self.shared = SharedState {
            generation: self.shared.generation + 1,
            message_generation: self.shared.message_generation + 1,
            initial_generation: self.shared.initial_generation + 1,
            mutation_running: self.shared.mutation_running,
            uploads_running: self.shared.uploads_running,
            creations_running: self.shared.creations_running,
            ..SharedState::default()
        };
        if self.channel_details_open {
            self.refresh_shared_items(cx);
        }
        self.reload_channel_tabs(cx);
    }

    pub(super) fn reload_channel_tabs(&mut self, cx: &mut Context<Self>) {
        let state = self.app.read(cx);
        let tabs = match self.current.as_ref().map(|current| &current.selection) {
            Some(Selection::Channel(channel_id)) => state.store.channel_tabs(channel_id).ok(),
            Some(Selection::Chat(chat_id)) => state.chat_tabs.get(chat_id).cloned(),
            None => None,
        }
        .unwrap_or_default();
        if tabs != self.channel_tabs {
            self.channel_tabs = tabs;
            cx.notify();
        }
    }

    /// What the first tab and the line under the channel name call the posts.
    pub(super) fn posts_label(&self, cx: &App) -> String {
        posts_label_of(self.channel_kind(cx))
    }

    /// What the tabs need beside the title. `None` for a chat that can still fold its buttons.
    pub(super) fn tabs_min_width(&self) -> Option<f32> {
        if self.foldable_chat_id().is_some() && !self.header_overflows() {
            return None;
        }
        Some(self.header_fit.folded_tabs_width())
    }

    pub(super) fn render_tab_bar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.channel_id().filter(|_| self.in_feed())?;
        let available = self.room_for_tabs(window, cx);
        Some(render_tab_bar(
            &self.channel_tabs,
            self.pane,
            &self.posts_label(cx),
            available,
            self.header_fit.record_tabs(),
            &self.tab_bar_actions(cx),
        ))
    }

    /// What the tabs of a chat or channel may take, also keeping the title its room.
    pub(super) fn room_for_tabs(&self, window: &Window, cx: &App) -> f32 {
        self.header_fit
            .folded_tabs(if self.channel_tabs.is_empty() {
                0.
            } else {
                FOLDED_TABS_WIDTH
            });
        if self.tabs_below_title(window, cx) {
            self.header_width(window, cx) - 2. * super::HEADER_PADDING
        } else {
            self.header_fit.tab_room()
        }
    }

    pub(super) fn tab_bar_actions(&self, cx: &mut Context<Self>) -> TabBarActions {
        let (view, tab_view) = (cx.weak_entity(), cx.weak_entity());
        TabBarActions {
            select: Rc::new(move |pane, cx| {
                view.update(cx, |this, cx| this.select_pane(pane, cx)).ok();
            }),
            open: Rc::new(move |index, _, cx| {
                tab_view
                    .update(cx, |this, cx| this.open_channel_tab(index, cx))
                    .ok();
            }),
        }
    }

    fn open_channel_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.channel_tabs.get(index).cloned() else {
            return;
        };
        let resolved = self.tab_links.get(&tab.tab_id).map(String::as_str);
        match tab_action(&tab, resolved) {
            TabAction::Browser(url) => app_base::open_link::open_url(cx, &url),
            TabAction::ResolveLink => {
                if let Some(channel_id) = self.channel_id() {
                    self.resolve_tab_link(tab, channel_id, cx);
                }
            }
        }
    }

    fn resolve_tab_link(
        &mut self,
        tab: ChannelTabRecord,
        channel_id: String,
        cx: &mut Context<Self>,
    ) {
        let fallback = fallback_tab_link(&tab, &channel_id);
        let state = self.app.read(cx);
        let engine = state.engine.clone().filter(|_| !state.mode.demo);
        let Some(engine) = engine else {
            app_base::open_link::open_url(cx, &fallback);
            return;
        };
        let tab_id = tab.tab_id;
        let lookup = {
            let tab_id = tab_id.clone();
            runtime::spawn(async move { engine.channel_tab_web_url(&channel_id, &tab_id).await })
        };
        cx.spawn(async move |this, cx| {
            let link = lookup.await.ok().and_then(Result::ok).flatten();
            this.update(cx, |this, cx| {
                let target = match link {
                    Some(link) => {
                        this.tab_links.insert(tab_id, link.clone());
                        link
                    }
                    None => fallback,
                };
                app_base::open_link::open_url(cx, &target);
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn select_pane(&mut self, pane: ChannelPane, cx: &mut Context<Self>) {
        if self.pane == pane {
            return;
        }
        self.shared.cancel_bulk_delete();
        self.pane = pane;
        self.shared.cancel_remote_message_history();
        self.shared.message_cache.invalidate_pending();
        self.shared.message_generation += 1;
        self.shared.initial_generation += 1;
        self.shared.close_search();
        self.shared.selected.clear();
        self.shared.clear_edit();
        if matches!(&self.shared.listing, Listing::Ready(_)) {
            self.shared.invalidate_library_generation();
        }
        if pane == ChannelPane::Shared {
            self.refresh_shared_items(cx);
            if self.in_chat() {
                self.shared.scope = SharedScope::Messages;
            } else if self.shared.path.is_none() {
                self.load_library(cx);
            }
        }
        if pane == ChannelPane::Recap {
            self.open_recap_pane(cx);
        }
        cx.notify();
    }

    pub(super) fn refresh_shared_items(&mut self, cx: &mut Context<Self>) {
        let Some(conversation) = self.conversation_id() else {
            return;
        };
        let (store, epoch, shown) = {
            let state = self.app.read(cx);
            (
                state.store.clone(),
                state.org_visibility_epoch(),
                state.shown,
            )
        };
        if !shown || self.covered {
            return;
        }
        let context = (conversation.clone(), epoch);
        if self.shared.message_cache.context.as_ref() != Some(&context)
            || !self.shared.message_cache.matches_store(&store)
        {
            self.shared.message_cache = MessageCache {
                context: Some(context),
                store: Some(Arc::downgrade(&store)),
                ..Default::default()
            };
            self.shared.set_items(Vec::new());
            self.shared.message_generation += 1;
            self.shared.initial_generation += 1;
        }
        let limit = self.shared.message_cache.limit;
        let messages_visible = self.shared_active() && self.shared.scope == SharedScope::Messages;
        if limit == INITIAL_SHARED_CACHE_LIMIT {
            if self.shared.message_cache.pending.is_some() {
                self.shared.message_cache.dirty = true;
                return;
            }
            // Keep the existing immediate initial window for recap/details.
            match shared_cache_window(&store, &conversation, limit) {
                Ok(window) => self.shared.set_cache_window(window),
                Err(_) => {
                    self.shared.message_cache.failed = true;
                    self.shared.message_cache.failed_limit = Some(limit);
                }
            }
            self.refresh_remote_history_availability(cx);
            cx.notify();
            return;
        }
        // Recap and the details flyout retain the original independent
        // initial cache. An expanded Shared scan never replaces their rows.
        if self.recap_active() || self.channel_details_open {
            if let Ok(window) =
                shared_cache_window(&store, &conversation, INITIAL_SHARED_CACHE_LIMIT)
            {
                self.shared.set_items(window.items);
            }
            cx.notify();
        }
        if !messages_visible {
            return;
        }
        if self.shared.message_cache.pending.is_some() {
            self.shared.message_cache.dirty = true;
            return;
        }
        self.read_expanded_shared_cache(limit, cx);
    }

    /// Re-entering the visible organization/view without a Messages event
    /// must repopulate its initial cache. Never silently expand a new context.
    pub(super) fn refresh_shared_after_visibility_change(&mut self, cx: &mut Context<Self>) {
        if self.covered
            || (!self.shared_active() && !self.recap_active() && !self.channel_details_open)
        {
            return;
        }
        let state = self.app.read(cx);
        if !state.shown {
            return;
        }
        if !self.initial_message_cache_current(cx) {
            self.refresh_shared_items(cx);
        } else {
            self.refresh_remote_history_availability(cx);
            cx.notify();
        }
    }

    fn read_expanded_shared_cache(&mut self, limit: usize, cx: &mut Context<Self>) {
        if self.shared.message_cache.pending.is_some() {
            return;
        }
        let Some((conversation, epoch)) = self.shared.message_cache.context.clone() else {
            return;
        };
        let store = self.app.read(cx).store.clone();
        let marker = Arc::new(());
        self.shared.message_cache.pending = Some(marker.clone());
        self.shared.message_cache.failed = false;
        self.shared.message_cache.failed_limit = None;
        cx.notify();
        let scanned_store = store.clone();
        let scanned_conversation = conversation.clone();
        let work = cx.background_executor().spawn(async move {
            shared_cache_window(&scanned_store, &scanned_conversation, limit)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                if !this
                    .shared
                    .message_cache
                    .pending
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &marker))
                {
                    return;
                }
                let dirty = this.shared.message_cache.dirty;
                this.shared.message_cache.invalidate_pending();
                let state = this.app.read(cx);
                let current = state.shown
                    && !this.covered
                    && state.org_visibility_epoch() == epoch
                    && Arc::ptr_eq(&state.store, &store)
                    && this.shared.message_cache.matches_store(&state.store)
                    && this.conversation_id().as_deref() == Some(conversation.as_str())
                    && this.shared.message_cache.context.as_ref() == Some(&(conversation, epoch));
                if !current {
                    return;
                }
                match result {
                    Ok(window) => {
                        this.shared.set_cache_window(window);
                        if dirty {
                            this.refresh_shared_items(cx);
                        }
                    }
                    Err(_) => {
                        this.shared.message_cache.failed = true;
                        this.shared.message_cache.failed_limit = Some(limit);
                    }
                }
                this.refresh_remote_history_availability(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn initial_message_cache_current(&self, cx: &App) -> bool {
        let state = self.app.read(cx);
        state.shown
            && !self.covered
            && self.shared.message_cache.matches_store(&state.store)
            && self
                .shared
                .message_cache
                .context
                .as_ref()
                .is_some_and(|(conversation, epoch)| {
                    *epoch == state.org_visibility_epoch()
                        && self.conversation_id().as_deref() == Some(conversation.as_str())
                })
    }

    pub(super) fn initial_shared_items(&self, cx: &App) -> &[SharedItem] {
        if self.initial_message_cache_current(cx) {
            &self.shared.items
        } else {
            &[]
        }
    }

    pub(super) fn initial_shared_generation(&self) -> u64 {
        self.shared.initial_generation
    }

    fn current_message_cache(&self, cx: &App) -> bool {
        self.shared_active()
            && self.shared.scope == SharedScope::Messages
            && self.initial_message_cache_current(cx)
    }

    fn remote_history_work_context(&self, cx: &App) -> Option<(Arc<Engine>, RemoteHistoryContext)> {
        if !self.current_message_cache(cx) || self.in_chat() {
            return None;
        }
        let state = self.app.read(cx);
        if state.mode.demo || state.mode.context != state::account_context::TeamsContext::Work {
            return None;
        }
        let conversation = match &self.current.as_ref()?.selection {
            Selection::Channel(channel) => channel.clone(),
            _ => return None,
        };
        let engine = state.engine.clone()?;
        if !Arc::ptr_eq(engine.store(), &state.store) {
            return None;
        }
        let session = engine.remote().session();
        if !session.is_native() || session.is_revoked() {
            return None;
        }
        let guard = session.epoch_guard(session.cache_key())?;
        let context = RemoteHistoryContext {
            conversation,
            org_epoch: state.org_visibility_epoch(),
            engine: Arc::downgrade(&engine),
            store: Arc::downgrade(&state.store),
            session: guard,
        };
        Some((engine, context))
    }

    fn remote_history_context_current(&self, previous: &RemoteHistoryContext, cx: &App) -> bool {
        let Some((engine, current)) = self.remote_history_work_context(cx) else {
            return false;
        };
        previous.conversation == current.conversation
            && previous.org_epoch == current.org_epoch
            && previous.session.is_current()
            && previous.session.expected_key() == current.session.expected_key()
            && previous
                .engine
                .upgrade()
                .is_some_and(|original| Arc::ptr_eq(&original, &engine))
            && previous
                .store
                .upgrade()
                .is_some_and(|original| Arc::ptr_eq(&original, engine.store()))
    }

    fn remote_history_cache_ready(&self, cx: &App) -> bool {
        self.current_message_cache(cx)
            && !self.shared.message_cache.more
            && self.shared.message_cache.scanned < MAX_SHARED_CACHE_LIMIT
            && self.shared.message_cache.pending.is_none()
            && !self.shared.message_cache.failed
    }

    fn remote_history_local_ready(&self, cx: &App) -> bool {
        self.remote_history_cache_ready(cx) && self.remote_history_work_context(cx).is_some()
    }

    // The sample history is confined to the synthetic, in-memory demo store.
    // It never creates a Work history plan or starts a network read.
    fn demo_remote_history_context(&self, cx: &App) -> Option<Arc<store::Store>> {
        if !self.remote_history_cache_ready(cx)
            || self.conversation_id().as_deref() != Some(crate::demo::DEMO_SHARED_HISTORY_CHANNEL)
        {
            return None;
        }
        let state = self.app.read(cx);
        if !state.mode.demo
            || state.mode.context != state::account_context::TeamsContext::Work
            || state.engine.is_some()
            || !matches!(&self.current.as_ref()?.selection, Selection::Channel(_))
            || state.store.meta("me_user_id").ok().flatten().as_deref()
                != Some(crate::demo::DEMO_USER_ID)
        {
            return None;
        }
        Some(state.store.clone())
    }

    fn demo_remote_history_loaded(&self, cx: &App) -> Option<bool> {
        let store = self.demo_remote_history_context(cx)?;
        crate::demo::shared_history_demo_loaded(&store).ok()
    }

    fn load_demo_remote_history(&mut self, generation: u64, cx: &mut Context<Self>) -> bool {
        let Some(store) = self.demo_remote_history_context(cx) else {
            return false;
        };
        if generation != self.shared.message_generation
            || crate::demo::shared_history_demo_loaded(&store).ok() != Some(false)
        {
            return true;
        }
        match crate::demo::load_shared_history_demo(&store) {
            Ok(_) => {
                self.shared.message_generation += 1;
                self.refresh_shared_items(cx);
            }
            Err(_) => self.show_notice(&tr("shared_tab.remote_history_unavailable"), cx),
        }
        cx.notify();
        true
    }

    fn refresh_remote_history_availability(&mut self, cx: &mut Context<Self>) {
        if self
            .shared
            .message_cache
            .remote
            .context
            .as_ref()
            .is_some_and(|context| !self.remote_history_context_current(context, cx))
        {
            self.shared.cancel_remote_message_history();
            self.shared.message_generation += 1;
        }
        if self.shared.message_cache.remote.context.is_some() {
            return;
        }
        // Probe only local state after a successful scan. A fresh plan is
        // created at the user's click, not while painting the button.
        let available = self.remote_history_local_ready(cx)
            && self
                .remote_history_work_context(cx)
                .is_some_and(|(engine, context)| {
                    engine
                        .shared_channel_history_plan(&context.conversation)
                        .ok()
                        .flatten()
                        .is_some()
                });
        self.shared.message_cache.remote.available = available;
    }

    fn register_remote_history_cancellation(
        &self,
        context: &RemoteHistoryContext,
        cx: &mut Context<Self>,
    ) -> Option<Arc<AtomicBool>> {
        let cancelled = Arc::new(AtomicBool::new(false));
        self.app
            .update(cx, |state, _| {
                state.register_org_leave_cancellation(context.org_epoch, &cancelled)
            })
            .then_some(cancelled)
    }

    fn start_remote_history(&mut self, generation: u64, cx: &mut Context<Self>) {
        if self.load_demo_remote_history(generation, cx) {
            return;
        }
        if generation != self.shared.message_generation
            || !self.remote_history_local_ready(cx)
            || !self.shared.message_cache.remote.can_start()
        {
            return;
        }
        if self
            .shared
            .message_cache
            .remote
            .context
            .as_ref()
            .is_some_and(|previous| !self.remote_history_context_current(previous, cx))
        {
            self.shared.cancel_remote_message_history();
            self.shared.message_generation += 1;
            cx.notify();
            return;
        }
        let Some((engine, context)) = self.remote_history_work_context(cx) else {
            return;
        };
        let remote = &mut self.shared.message_cache.remote;
        let mut plan = match remote.plan.take() {
            Some(plan) => plan,
            None if remote.context.is_none() && remote.available => {
                match engine.shared_channel_history_plan(&context.conversation) {
                    Ok(Some(plan)) => plan,
                    result => {
                        remote.available = false;
                        remote.context = Some(context);
                        remote.status = Some(RemoteHistoryStatus::Failed(
                            result.err().unwrap_or(SharedChannelHistoryError::Stale),
                        ));
                        cx.notify();
                        return;
                    }
                }
            }
            None => return,
        };
        if !context.session.is_current() || !plan.can_continue() {
            remote.available = false;
            remote.context = Some(context);
            remote.status = Some(RemoteHistoryStatus::Failed(
                SharedChannelHistoryError::Stale,
            ));
            cx.notify();
            return;
        }
        remote.context = Some(context.clone());
        remote.available = false;
        // Switching away from this organization synchronously sets the
        // original operation's flag, even before a view event or watcher.
        let Some(flag) = self.register_remote_history_cancellation(&context, cx) else {
            self.shared.message_cache.remote.status = Some(RemoteHistoryStatus::Failed(
                SharedChannelHistoryError::Stale,
            ));
            cx.notify();
            return;
        };
        let stopped = flag.clone();
        let (receiver, abort) = runtime::spawn_abortable(async move {
            let result = plan.load_next(&stopped).await;
            (plan, result)
        });
        self.shared.message_cache.remote.pending = Some(PendingRemoteHistory {
            flag: flag.clone(),
            abort: Some(abort),
        });
        self.shared.message_generation += 1;
        cx.notify();

        let (watch_context, watch_flag) = (context.clone(), flag.clone());
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        if !this.shared.message_cache.remote.owns(&watch_flag) {
                            return false;
                        }
                        if watch_flag.load(Ordering::Acquire)
                            || !this.remote_history_context_current(&watch_context, cx)
                        {
                            this.shared.cancel_remote_message_history();
                            this.shared.message_generation += 1;
                            cx.notify();
                            return false;
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            let result = receiver.await.ok();
            this.update(cx, |this, cx| {
                this.finish_remote_history(context, flag, result, cx);
            })
            .ok();
        })
        .detach();
    }

    fn finish_remote_history(
        &mut self,
        context: RemoteHistoryContext,
        flag: Arc<AtomicBool>,
        result: Option<(
            SharedChannelHistoryPlan,
            Result<SharedChannelHistoryProgress, SharedChannelHistoryError>,
        )>,
        cx: &mut Context<Self>,
    ) {
        if !self.shared.message_cache.remote.owns(&flag) {
            return;
        }
        if !self.remote_history_context_current(&context, cx)
            || !self.shared.message_cache.remote.finish(&flag)
        {
            self.shared.cancel_remote_message_history();
            self.shared.message_generation += 1;
            cx.notify();
            return;
        }
        let remote = &mut self.shared.message_cache.remote;
        let committed = match result {
            Some((plan, outcome)) => {
                if plan.can_continue() {
                    remote.plan = Some(plan);
                }
                match outcome {
                    Ok(progress) => {
                        remote.status = Some(RemoteHistoryStatus::Progress(progress));
                        true
                    }
                    Err(error) => {
                        remote.status = Some(RemoteHistoryStatus::Failed(error));
                        false
                    }
                }
            }
            None => {
                remote.status = Some(RemoteHistoryStatus::Failed(
                    SharedChannelHistoryError::Unavailable,
                ));
                false
            }
        };
        self.shared.message_generation += 1;
        if committed {
            // No MessagesChanged event, receipt, viewport movement, or normal
            // Posts cursor update: refresh only this original Shared cache.
            self.refresh_shared_items(cx);
        }
        cx.notify();
    }

    fn download_library_entry(
        &mut self,
        conversation_id: &str,
        entry: &DriveEntry,
        cx: &mut Context<Self>,
    ) {
        let source =
            DownloadSource::Library(library_file(entry, self.shared.listed_at, Instant::now()));
        self.activate_file(conversation_id, LIBRARY_KEY, file_card(entry), source, cx);
    }

    fn current_library_generation(&self, generation: u64) -> bool {
        self.shared.scope == SharedScope::Library
            && self.shared_active()
            && generation == self.shared.generation
    }

    fn library_entry(&self, index: usize, generation: u64) -> Option<DriveEntry> {
        if !self.current_library_generation(generation) {
            return None;
        }
        self.shared.listed_entry(index, generation).cloned()
    }

    fn library_download_states(
        &self,
        downloads: &crate::downloads::Downloads,
    ) -> Vec<Option<crate::downloads::DownloadState>> {
        let conversation_id = self.conversation_id().unwrap_or_default();
        let Listing::Ready(entries) = &self.shared.listing else {
            return Vec::new();
        };
        entries
            .iter()
            .map(|entry| {
                let key = DownloadKey::new(&conversation_id, LIBRARY_KEY, &entry.web_url);
                downloads.state(&key).cloned()
            })
            .collect()
    }

    pub(super) fn item_download_states(
        &self,
        downloads: &crate::downloads::Downloads,
    ) -> Vec<Option<crate::downloads::DownloadState>> {
        let conversation_id = self.conversation_id().unwrap_or_default();
        self.shared
            .items
            .iter()
            .map(|item| match &item.content {
                SharedContent::File(card) => {
                    let key = DownloadKey::new(&conversation_id, &item.message_id, &card.open_url);
                    downloads.state(&key).cloned()
                }
                SharedContent::Link(_) => None,
            })
            .collect()
    }

    pub(super) fn render_shared(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.weak_entity();
        let run: SharedRun = Rc::new(move |command, window, cx| {
            view.update(cx, |this, cx| this.run_shared(command, window, cx))
                .ok();
        });
        let state = self.app.read(cx);
        let downloads = &state.downloads;
        if let Some(panel) = self
            .shared
            .access_overview
            .as_ref()
            .filter(|panel| self.access_panel_current(panel, cx))
        {
            let view = match &panel.state {
                AccessPanelState::Loading => AccessOverviewView::Loading,
                AccessPanelState::Ready(overview) => AccessOverviewView::Ready(overview),
                AccessPanelState::Failed(message) => AccessOverviewView::Failed(message),
            };
            return render_access_overview(
                &panel.context.entry.name,
                panel.context.demo,
                view,
                &run,
            );
        }
        match self.shared.scope {
            SharedScope::Library => {
                let status = self
                    .shared
                    .bulk_delete_progress
                    .map(|(count, total)| {
                        tr_with(
                            "shared_tab.bulk_delete_result",
                            &[("count", &count.to_string()), ("total", &total.to_string())],
                        )
                    })
                    .or_else(|| {
                        (self.shared.uploads_running > 0).then(|| {
                            crate::i18n::tr_with(
                                "conversation.notice.uploading",
                                &[("count", &self.shared.uploads_running.to_string())],
                            )
                        })
                    });
                render_library(
                    LibraryView {
                        path: self.shared.path.as_ref(),
                        listing: &self.shared.listing,
                        selected: &self.shared.selected,
                        bulk_delete_operation: self
                            .shared
                            .bulk_delete_cancel
                            .as_ref()
                            .and(self.shared.mutation_running),
                        can_delete_selected: self.library_mutation_allowed(cx)
                            && self
                                .shared
                                .selected_mutable_files(self.shared.generation)
                                .is_some(),
                        access_overview_available: state.mode.demo
                            || state
                                .engine
                                .as_ref()
                                .is_some_and(|engine| engine.can_attempt_access_overview()),
                        folder_archive_available: state.mode.demo
                            || state
                                .engine
                                .as_ref()
                                .is_some_and(|engine| engine.can_attempt_folder_download()),
                        can_download_selected: self
                            .shared
                            .selected_files(self.shared.generation)
                            .is_some(),
                        query: &self.shared.query,
                        sort: self.shared.sort,
                        search: self.shared.search.as_ref().map(|(input, _)| input),
                        new_folder: self
                            .new_folder_input
                            .as_ref()
                            .filter(|_| self.shared.new_folder_open),
                        renaming: self.shared.rename_entry.is_some(),
                        writable: self.library_mutation_allowed(cx),
                        can_write: !state.mode.read_only && self.shared.mutation_running.is_none(),
                        generation: self.shared.generation,
                        status: status.as_deref(),
                        download_states: self.library_download_states(downloads),
                    },
                    &run,
                )
            }
            SharedScope::Messages => {
                let current = self.current_message_cache(cx);
                let page = if current {
                    self.shared.message_page()
                } else {
                    let now = Local::now();
                    shared_result_page(
                        &[],
                        MessageFilter::All,
                        "",
                        now.date_naive(),
                        now.offset().fix(),
                        0,
                    )
                };
                let conversation = self.conversation_id().unwrap_or_default();
                let download_states = page
                    .groups
                    .iter()
                    .flat_map(|(_, indices)| indices)
                    .filter_map(|&index| {
                        let item = self.shared.message_items().get(index)?;
                        let SharedContent::File(card) = &item.content else {
                            return None;
                        };
                        let key = DownloadKey::new(&conversation, &item.message_id, &card.open_url);
                        downloads.state(&key).cloned().map(|state| (index, state))
                    })
                    .collect();
                let demo_history = self.demo_remote_history_loaded(cx);
                render_messages(
                    MessagesView {
                        items: if current {
                            self.shared.message_items()
                        } else {
                            &[]
                        },
                        generation: self.shared.message_generation,
                        filter: self.shared.filter,
                        query: &self.shared.query,
                        search: self.shared.search.as_ref().map(|(input, _)| input),
                        download_states,
                        has_library: !self.in_chat(),
                        page,
                        scanned: if current {
                            self.shared.message_cache.scanned
                        } else {
                            0
                        },
                        cache_ready: current,
                        cache_more: current && self.shared.message_cache.more,
                        cache_can_expand: current && self.shared.message_cache.expandable(),
                        cache_loading: current && self.shared.message_cache.pending.is_some(),
                        cache_failed: current && self.shared.message_cache.failed,
                        remote_history_available: demo_history == Some(false)
                            || (self.remote_history_local_ready(cx)
                                && self.shared.message_cache.remote.can_start()),
                        remote_history_demo: demo_history.is_some(),
                        remote_history_status: if demo_history == Some(true) {
                            Some(format!(
                                "{} · {} {}",
                                tr("title_bar.demo"),
                                tr_with(
                                    "shared_tab.remote_history_progress",
                                    &[("count", "2"), ("pages", "1")]
                                ),
                                tr("shared_tab.remote_history_end")
                            ))
                        } else {
                            current
                                .then(|| {
                                    let remote = &self.shared.message_cache.remote;
                                    if remote.context.as_ref().is_some_and(|context| {
                                        self.remote_history_context_current(context, cx)
                                    }) {
                                        remote.status_text()
                                    } else {
                                        None
                                    }
                                })
                                .flatten()
                        },
                    },
                    &run,
                )
            }
        }
    }

    pub(super) fn run_shared(
        &mut self,
        command: SharedCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(panel) = self.shared.access_overview.as_ref() {
            if self.access_panel_current(panel, cx) {
                // The access panel replaces the visible library row actions.
                // A late command from a hidden menu must not act on the row.
                if command != SharedCommand::CloseAccessOverview {
                    return;
                }
            } else {
                // render_shared already falls back to the library when the
                // original context is stale; don't let its stored panel
                // suppress commands from the now-visible library.
                self.shared.access_overview = None;
                cx.notify();
            }
        }
        let conversation_id = self.conversation_id().unwrap_or_default();
        match command {
            SharedCommand::Scope(scope) => {
                if self.shared.scope != scope {
                    self.shared.cancel_bulk_delete();
                    self.shared.cancel_remote_message_history();
                    self.shared.message_cache.invalidate_pending();
                    self.shared.message_generation += 1;
                    self.shared.close_search();
                    self.shared.selected.clear();
                    self.shared.clear_edit();
                    if matches!(&self.shared.listing, Listing::Ready(_)) {
                        self.shared.invalidate_library_generation();
                    }
                }
                self.shared.scope = scope;
                if scope == SharedScope::Messages {
                    self.refresh_shared_items(cx);
                }
                cx.notify();
            }
            SharedCommand::ExpandMessageCache(generation) => {
                if self.current_message_cache(cx)
                    && generation == self.shared.message_generation
                    && self.shared.message_cache.expandable()
                {
                    let limit = (self.shared.message_cache.limit + SHARED_CACHE_STEP)
                        .min(MAX_SHARED_CACHE_LIMIT);
                    self.read_expanded_shared_cache(limit, cx);
                }
            }
            SharedCommand::LoadRemoteHistory(generation) => {
                self.start_remote_history(generation, cx)
            }
            SharedCommand::RetryMessageCache(generation) => {
                if self.current_message_cache(cx)
                    && generation == self.shared.message_generation
                    && self.shared.message_cache.pending.is_none()
                {
                    let failed = self
                        .shared
                        .message_cache
                        .failed_limit
                        .unwrap_or(self.shared.message_cache.limit);
                    if failed > INITIAL_SHARED_CACHE_LIMIT {
                        self.read_expanded_shared_cache(failed, cx);
                    } else {
                        self.refresh_shared_items(cx);
                    }
                }
            }
            SharedCommand::MessagePage(requested, generation) => {
                if self.current_message_cache(cx) && generation == self.shared.message_generation {
                    let page = self.shared.message_page();
                    let next = requested.min(page.pages - 1);
                    if next != page.page {
                        self.shared.message_cache.page = next;
                        self.shared.message_generation += 1;
                        cx.notify();
                    }
                }
            }
            SharedCommand::Filter(filter) => {
                self.shared.set_filter(filter);
                cx.notify();
            }
            SharedCommand::ToggleSearch => self.toggle_shared_search(window, cx),
            SharedCommand::Sort(field) => {
                self.shared.set_sort(self.shared.sort.select(field));
                cx.notify();
            }
            SharedCommand::SortDirection(descending) => {
                self.shared.set_sort(LibrarySort {
                    descending,
                    ..self.shared.sort
                });
                cx.notify();
            }
            SharedCommand::Crumb(index) => {
                self.shared.close_search();
                if let Some(path) = self.shared.path.as_mut() {
                    path.go_to(index);
                }
                self.shared.new_folder_open = false;
                self.load_library(cx);
            }
            SharedCommand::SelectFile(index, checked, generation) => {
                if !self.current_library_generation(generation) {
                    return;
                }
                self.shared.select_file(index, checked);
                cx.notify();
            }
            SharedCommand::SelectAllFiles(checked, generation) => {
                if !self.current_library_generation(generation) {
                    return;
                }
                self.shared.select_all_files(checked);
                cx.notify();
            }
            SharedCommand::CopySelectedLinks(generation) => {
                if !self.current_library_generation(generation) {
                    return;
                }
                if let Some(links) = self.shared.selected_links() {
                    cx.write_to_clipboard(ClipboardItem::new_string(links));
                    self.app.update(cx, |state, cx| {
                        state.raise_notice(tr("common.copied"), None, cx)
                    });
                }
            }
            SharedCommand::DownloadSelected(generation) => {
                self.download_selected(generation, cx);
            }
            SharedCommand::DeleteSelected(generation) => {
                if let Some(plan) = self.bulk_delete_plan(generation, cx) {
                    self.close_new_folder(cx);
                    confirm_bulk_delete(cx.entity(), plan, window, cx);
                }
            }
            SharedCommand::CancelBulkDelete(operation) => {
                if self.shared.mutation_running == Some(operation) {
                    self.shared.cancel_bulk_delete();
                    cx.notify();
                }
            }
            SharedCommand::Open(index, generation) => {
                let Some(entry) = self.library_entry(index, generation) else {
                    return;
                };
                if entry.is_folder() {
                    self.shared.close_search();
                    if let Some(path) = self.shared.path.as_mut() {
                        path.enter(&entry);
                    }
                    self.shared.new_folder_open = false;
                    self.load_library(cx);
                } else {
                    let card = file_card(&entry);
                    let source = DownloadSource::Library(library_file(
                        &entry,
                        self.shared.listed_at,
                        Instant::now(),
                    ));
                    if !self.preview_file(card.clone(), source.clone(), LIBRARY_KEY, window, cx) {
                        self.activate_file(&conversation_id, LIBRARY_KEY, card, source, cx);
                    }
                }
            }
            SharedCommand::OpenInBrowser(index, generation) => {
                if let Some(entry) = self.library_entry(index, generation) {
                    app_base::open_link::open_url(cx, &entry.web_url);
                }
            }
            SharedCommand::Download(index, generation) => {
                if let Some(entry) = self.library_entry(index, generation) {
                    self.download_library_entry(&conversation_id, &entry, cx);
                }
            }
            SharedCommand::DownloadFolder(index, generation) => {
                self.download_folder_archive(index, generation, cx);
            }
            SharedCommand::AccessOverview(index, generation) => {
                self.open_access_overview(index, generation, cx)
            }
            SharedCommand::CloseAccessOverview => {
                self.shared.access_overview = None;
                cx.notify();
            }
            SharedCommand::CopyLink(index, generation) => {
                if let Some(entry) = self.library_entry(index, generation) {
                    cx.write_to_clipboard(ClipboardItem::new_string(entry.web_url));
                    self.app.update(cx, |state, cx| {
                        state.raise_notice(
                            crate::i18n::tr("conversation.notice.link_copied"),
                            None,
                            cx,
                        )
                    });
                }
            }
            SharedCommand::Rename(index, generation) => {
                if self.library_mutation_allowed(cx)
                    && let Some(entry) = self.shared.mutable_entry(index, generation)
                {
                    self.open_name_input(Some(entry), window, cx);
                }
            }
            SharedCommand::Delete(index, generation) => {
                if self.library_mutation_allowed(cx)
                    && let Some(entry) = self.shared.mutable_entry(index, generation)
                {
                    self.close_new_folder(cx);
                    confirm_delete(cx.entity(), entry, window, cx);
                }
            }
            SharedCommand::Retry => self.load_library(cx),
            SharedCommand::ToggleNewFolder => self.toggle_new_folder(window, cx),
            SharedCommand::Upload => self.pick_upload(cx),
            SharedCommand::OpenSharePoint => {
                if let Some(path) = &self.shared.path {
                    app_base::open_link::open_url(cx, path.current_web_url());
                }
            }
            SharedCommand::MessageItem(index, generation, action) => {
                if !self.current_message_cache(cx) {
                    return;
                }
                let Some(item) = self.shared.visible_message_item(index, generation).cloned()
                else {
                    return;
                };
                self.run_shared_item(item, action, &conversation_id, window, cx);
            }
            SharedCommand::RecapItem(index, generation, action) => {
                if !self.recap_active()
                    || !self.initial_message_cache_current(cx)
                    || generation != self.shared.initial_generation
                {
                    return;
                }
                let Some(item) = self
                    .shared
                    .initial_item(index, generation)
                    .filter(|item| matches!(item.content, SharedContent::File(_)))
                    .cloned()
                else {
                    return;
                };
                self.run_shared_item(item, action, &conversation_id, window, cx);
            }
            // The recap UI wrapper maps these local display indices to a
            // generation-checked RecapItem. No naked index can act here.
            SharedCommand::OpenItem(_) | SharedCommand::JumpToPost(_) => {}
        }
    }

    fn run_shared_item(
        &mut self,
        item: SharedItem,
        action: MessageItemAction,
        conversation_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            MessageItemAction::CopyLink => {
                if let Some(url) = item.copy_url()
                    && !app_ui_kit::copy_guard::refused(cx)
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(url.to_owned()));
                    self.app.update(cx, |state, cx| {
                        state.raise_notice(tr("conversation.notice.link_copied"), None, cx)
                    });
                }
            }
            MessageItemAction::Open => match item.content {
                SharedContent::File(card) => {
                    if !self.preview_file(
                        card.clone(),
                        DownloadSource::Share,
                        &item.message_id,
                        window,
                        cx,
                    ) {
                        self.activate_file(
                            conversation_id,
                            &item.message_id,
                            card,
                            DownloadSource::Share,
                            cx,
                        );
                    }
                }
                SharedContent::Link(url) => app_base::open_link::open_url(cx, &url),
            },
            MessageItemAction::JumpToPost => {
                self.select_pane(ChannelPane::Posts, cx);
                self.jump_to_message(conversation_id, &item.message_id, cx);
            }
        }
    }

    pub(super) fn access_overview_active(&self, cx: &App) -> bool {
        self.shared
            .access_overview
            .as_ref()
            .is_some_and(|panel| self.access_panel_current(panel, cx))
    }

    fn access_panel_current(&self, panel: &AccessPanel, cx: &App) -> bool {
        !panel.cancelled.load(Ordering::Acquire)
            && (panel.context.demo
                || panel
                    .session_guard
                    .as_ref()
                    .is_some_and(|guard| guard.is_current()))
            && self.folder_archive_context_matches(&panel.context, cx)
    }

    fn open_access_overview(&mut self, index: usize, generation: u64, cx: &mut Context<Self>) {
        let Some(entry) = self.library_entry(index, generation) else {
            return;
        };
        let Some(folder) = self.shared.path.as_ref().map(|p| p.current().clone()) else {
            return;
        };
        let Some(conversation) = self.conversation_id() else {
            return;
        };
        if entry.is_folder()
            || entry.drive_id != folder.drive_id
            || entry.id == folder.item_id
            || entry.parent_item_id.as_deref() != Some(folder.item_id.as_str())
        {
            return;
        }
        let (demo, engine, epoch, shown) = {
            let state = self.app.read(cx);
            (
                state.mode.demo,
                state.engine.clone(),
                state.org_visibility_epoch(),
                state.shown,
            )
        };
        if !shown || self.covered {
            return;
        }
        if !demo
            && !engine
                .as_ref()
                .is_some_and(|engine| engine.can_attempt_access_overview())
        {
            self.show_notice(&tr("shared_tab.access_unavailable"), cx);
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        if !self.app.update(cx, |state, _| {
            state.register_org_leave_cancellation(epoch, &cancelled)
        }) {
            return;
        }
        let guard = if demo {
            None
        } else {
            engine
                .as_ref()
                .and_then(|engine| engine.access_overview_guard())
        };
        if !demo && guard.is_none() {
            return;
        }
        let context = FolderArchiveContext {
            conversation,
            folder,
            entry,
            index,
            generation,
            org_epoch: epoch,
            demo,
            engine: if demo {
                None
            } else {
                engine.as_ref().map(Arc::downgrade)
            },
        };
        let (parent, listed) = (context.folder.clone(), context.entry.clone());
        // This replaces the visible library pane. Cancel only unconfirmed
        // ZIP preparation/picker, not the AppState-owned confirmed download.
        self.shared.pending_folder_archive = None;
        self.shared.access_overview = Some(AccessPanel {
            context,
            cancelled: cancelled.clone(),
            session_guard: guard.clone(),
            state: if demo {
                AccessPanelState::Ready(demo_access_overview())
            } else {
                AccessPanelState::Loading
            },
        });
        cx.notify();
        if demo {
            return;
        }
        let Some(engine) = engine else {
            return;
        };
        let flag = cancelled.clone();
        let Some(guard) = guard else {
            return;
        };
        let receiver = runtime::spawn(async move {
            if !guard.is_current() {
                return Err(AccessOverviewError::Stopped);
            }
            engine
                .library_access_overview(&parent, &listed, guard.expected_key(), &flag)
                .await
        });
        cx.spawn(async move |this, cx| {
            let result = receiver
                .await
                .unwrap_or(Err(AccessOverviewError::Unavailable));
            this.update(cx, |this, cx| {
                let same = this
                    .shared
                    .access_overview
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(&p.cancelled, &cancelled));
                if !same {
                    return;
                }
                let current = this
                    .shared
                    .access_overview
                    .as_ref()
                    .is_some_and(|p| this.access_panel_current(p, cx));
                if !current {
                    this.shared.access_overview = None;
                    cx.notify();
                    return;
                }
                if let Some(panel) = this.shared.access_overview.as_mut() {
                    panel.state = match result {
                        Ok(overview) => AccessPanelState::Ready(overview),
                        Err(error) => {
                            AccessPanelState::Failed(tr(access_overview_error_key(error)))
                        }
                    };
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn folder_archive_context_matches(&self, context: &FolderArchiveContext, cx: &App) -> bool {
        let state = self.app.read(cx);
        !self.covered
            && state.shown
            && state.org_visibility_epoch() == context.org_epoch
            && state.mode.demo == context.demo
            && self.conversation_id().as_deref() == Some(context.conversation.as_str())
            && self
                .shared
                .path
                .as_ref()
                .is_some_and(|path| path.current() == &context.folder)
            && self
                .library_entry(context.index, context.generation)
                .as_ref()
                == Some(&context.entry)
            && (context.demo
                || context
                    .engine
                    .as_ref()
                    .and_then(Weak::upgrade)
                    .zip(state.engine.as_ref())
                    .is_some_and(|(old, current)| Arc::ptr_eq(&old, current)))
    }

    fn download_folder_archive(&mut self, index: usize, generation: u64, cx: &mut Context<Self>) {
        let Some(entry) = self.library_entry(index, generation) else {
            return;
        };
        let Some(folder) = self.shared.path.as_ref().map(|p| p.current().clone()) else {
            return;
        };
        let Some(conversation) = self.conversation_id() else {
            return;
        };
        if !entry.is_folder() || !entry.can_modify_in(&folder) {
            return;
        }
        let (demo, engine, epoch, shown) = {
            let state = self.app.read(cx);
            (
                state.mode.demo,
                state.engine.clone(),
                state.org_visibility_epoch(),
                state.shown,
            )
        };
        if !shown || self.covered {
            return;
        }
        if !demo
            && !engine
                .as_ref()
                .is_some_and(|engine| engine.can_attempt_folder_download())
        {
            self.show_notice(&tr("shared_tab.folder_archive_unsupported"), cx);
            return;
        }
        let Some(permit) = try_folder_archive_permit() else {
            self.show_notice(&tr("shared_tab.folder_archive_busy"), cx);
            return;
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        if !self.app.update(cx, |state, _| {
            state.register_org_leave_cancellation(epoch, &cancelled)
        }) {
            return;
        }
        let context = FolderArchiveContext {
            conversation,
            folder,
            entry,
            index,
            generation,
            org_epoch: epoch,
            demo,
            engine: if demo {
                None
            } else {
                engine.as_ref().map(Arc::downgrade)
            },
        };
        self.shared.pending_folder_archive = Some(PendingFolderArchive {
            flag: cancelled.clone(),
            permit: Some(permit),
            preparation: None,
        });

        // In addition to synchronous generation invalidation, observe external
        // state changes (org/engine visibility, chat details closure) while
        // the picker or read-only scan is outstanding. A stale watcher never
        // cancels a successor because the ownership flag must match.
        let (watch_context, watch_flag) = (context.clone(), cancelled.clone());
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        if !this.shared.owns_folder_archive(&watch_flag) {
                            return false;
                        }
                        if watch_flag.load(Ordering::Acquire)
                            || !this.folder_archive_context_matches(&watch_context, cx)
                        {
                            this.shared.cancel_folder_archive_preparation(&watch_flag);
                            return false;
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();

        if demo {
            let result = PreparedFolderArchive::prepare_demo(
                &self.demo_library,
                &context.folder,
                &context.entry,
            );
            self.folder_archive_prepared(context, result, cancelled, cx);
            return;
        }
        let Some(engine) = engine else {
            self.shared.cancel_folder_archive_preparation(&cancelled);
            return;
        };
        let (parent, listed, flag) = (
            context.folder.clone(),
            context.entry.clone(),
            cancelled.clone(),
        );
        let (receiver, preparation) = runtime::spawn_abortable(async move {
            PreparedFolderArchive::prepare_work(&engine, &parent, &listed, &flag).await
        });
        if let Some(pending) = &mut self.shared.pending_folder_archive {
            pending.preparation = Some(preparation);
        } else {
            preparation.abort();
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = receiver
                .await
                .unwrap_or_else(|_| Err(FolderArchiveError::Stopped));
            this.update(cx, |this, cx| {
                this.folder_archive_prepared(context, result, cancelled, cx)
            })
            .ok();
        })
        .detach();
    }

    fn folder_archive_prepared(
        &mut self,
        context: FolderArchiveContext,
        result: Result<PreparedFolderArchive, FolderArchiveError>,
        cancelled: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        if !self.shared.owns_folder_archive(&cancelled) {
            return;
        }
        if cancelled.load(Ordering::Acquire) || !self.folder_archive_context_matches(&context, cx) {
            self.shared.cancel_folder_archive_preparation(&cancelled);
            return;
        }
        if let Some(pending) = &mut self.shared.pending_folder_archive {
            pending.preparation = None;
        }
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                self.shared.cancel_folder_archive_preparation(&cancelled);
                self.show_notice(&folder_archive_error_message(&error), cx);
                return;
            }
        };
        let ask = downloads::load_ask_where(&self.app.read(cx).store);
        if !ask {
            let directory = if context.demo {
                downloads::demo_directory()
            } else {
                downloads::downloads_directory()
            };
            if std::fs::create_dir_all(&directory).is_err() {
                self.shared.cancel_folder_archive_preparation(&cancelled);
                self.show_notice(&tr("shared_tab.folder_archive_failed"), cx);
                return;
            }
            self.queue_folder_archive(context, prepared, directory, cancelled, cx);
            return;
        }
        let prompt = tr_with(
            "shared_tab.folder_archive_destination",
            &[
                ("count", &prepared.file_count().to_string()),
                (
                    "size",
                    &app_base::format::file_size_label(prepared.total_bytes()),
                ),
            ],
        );
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn(async move |this, cx| {
            let directory = match receiver.await {
                Ok(Ok(Some(mut paths))) if paths.len() == 1 => paths.pop(),
                _ => None,
            };
            this.update(cx, |this, cx| {
                if let Some(directory) = directory {
                    this.queue_folder_archive(context, prepared, directory, cancelled, cx);
                } else {
                    this.shared.cancel_folder_archive_preparation(&cancelled);
                }
            })
            .ok();
        })
        .detach();
    }

    fn queue_folder_archive(
        &mut self,
        context: FolderArchiveContext,
        prepared: PreparedFolderArchive,
        directory: PathBuf,
        cancelled: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        // An abandoned picker or scan cannot take a later preparation's
        // permit or start an archive after the original context disappeared.
        if !self.shared.owns_folder_archive(&cancelled) {
            return;
        }
        if cancelled.load(Ordering::Acquire) || !self.folder_archive_context_matches(&context, cx) {
            self.shared.cancel_folder_archive_preparation(&cancelled);
            return;
        }
        let Some(destination) = downloads::BulkDestination::confirm(&directory) else {
            self.shared.cancel_folder_archive_preparation(&cancelled);
            self.show_notice(&tr("shared_tab.folder_archive_failed"), cx);
            return;
        };
        let Some(permit) = self.shared.take_folder_archive_permit(&cancelled) else {
            self.shared.cancel_folder_archive_preparation(&cancelled);
            return;
        };
        let target = directory.join(prepared.suggested_name());
        let started = self.app.update(cx, |state, cx| {
            state.start_folder_archive(
                &context.conversation,
                context.org_epoch,
                prepared,
                target,
                destination,
                cancelled,
                permit,
                cx,
            )
        });
        if !started {
            self.show_notice(&tr("shared_tab.folder_archive_cancelled"), cx);
        }
    }

    fn download_selected(&mut self, generation: u64, cx: &mut Context<Self>) {
        if !self.current_library_generation(generation) {
            return;
        }
        let Some(files) = self.shared.selected_files(generation) else {
            self.show_notice(&tr("shared_tab.bulk_unavailable"), cx);
            return;
        };
        let Some(conversation) = self.conversation_id() else {
            return;
        };
        let (demo, ask) = {
            let state = self.app.read(cx);
            (state.mode.demo, downloads::load_ask_where(&state.store))
        };
        if !ask {
            let directory = if demo {
                downloads::demo_directory()
            } else {
                downloads::downloads_directory()
            };
            if std::fs::create_dir_all(&directory).is_err() {
                self.show_notice(&tr("shared_tab.bulk_unavailable"), cx);
                return;
            }
            self.queue_selected_downloads(&conversation, generation, files, directory, cx);
            return;
        }
        // One destination for the batch, never a sequence of Save As dialogs.
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr("shared_tab.bulk_destination").into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = receiver.await else {
                return;
            };
            if paths.len() != 1 {
                return;
            }
            let directory = paths.remove(0);
            this.update(cx, |this, cx| {
                if directory.is_dir() {
                    this.queue_selected_downloads(&conversation, generation, files, directory, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn queue_selected_downloads(
        &mut self,
        conversation: &str,
        generation: u64,
        files: Vec<DriveEntry>,
        directory: PathBuf,
        cx: &mut Context<Self>,
    ) {
        // A delayed directory picker may return after navigation/selection changed.
        if self.conversation_id().as_deref() != Some(conversation)
            || !self.current_library_generation(generation)
            || self.shared.selected_files(generation).as_ref() != Some(&files)
        {
            self.app.update(cx, |state, cx| {
                state.raise_notice(tr("shared_tab.item_changed"), None, cx)
            });
            return;
        }
        let Some(destination) = downloads::BulkDestination::confirm(&directory) else {
            self.show_notice(&tr("shared_tab.bulk_unavailable"), cx);
            return;
        };
        let targets =
            downloads::bulk_targets(&directory, files.iter().map(|file| file.name.as_str()));
        let count = files.len();
        let started = self.app.update(cx, |state, cx| {
            let mut started = 0;
            for (file, target) in files.into_iter().zip(targets) {
                let key = DownloadKey::new(conversation, LIBRARY_KEY, &file.web_url);
                // Resolve each selected item afresh by drive/item identity, rather
                // than relying on a previously cached preauthorized download URL.
                let source = DownloadSource::Library(library_file(&file, None, Instant::now()));
                if state.start_bulk_download(
                    key,
                    file_card(&file),
                    source,
                    target,
                    destination.clone(),
                    cx,
                ) {
                    started += 1;
                }
            }
            state.raise_notice(
                tr_with(
                    "shared_tab.bulk_queued",
                    &[
                        ("count", &started.to_string()),
                        ("total", &count.to_string()),
                    ],
                ),
                None,
                cx,
            );
            started
        });
        if started > 0 {
            self.shared.selected.clear();
        }
        cx.notify();
    }

    fn toggle_shared_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.shared_active() {
            return;
        }
        if self.shared.search.is_some() {
            self.shared.close_search();
            window.focus(&self.focus_handle, cx);
        } else {
            let placeholder = match self.shared.scope {
                SharedScope::Library => "shared_tab.filter_folder",
                SharedScope::Messages => "shared_tab.filter_loaded",
            };
            let input = localized_input(move || tr(placeholder), window, cx);
            let subscription = cx.subscribe_in(&input, window, Self::on_shared_search_event);
            self.shared.search = Some((input.clone(), subscription));
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }

    pub(super) fn shared_search_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.shared_active()
            && self
                .shared
                .search
                .as_ref()
                .is_some_and(|(input, _)| input.read(cx).focus_handle(cx).is_focused(window))
    }

    pub(super) fn close_shared_search_on_escape(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.shared_active() {
            return false;
        }
        let Some((input, _)) = self.shared.search.as_ref() else {
            return false;
        };
        let input = input.clone();
        if !input.read(cx).focus_handle(cx).is_focused(window)
            || input.update(cx, |input, cx| {
                input.marked_text_range(window, cx).is_some()
            })
        {
            return false;
        }
        self.toggle_shared_search(window, cx);
        true
    }

    fn on_shared_search_event(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, InputEvent::Change)
            && self.shared_active()
            && self
                .shared
                .search
                .as_ref()
                .is_some_and(|(active, _)| active.entity_id() == input.entity_id())
        {
            self.shared.set_query(input.read(cx).value().to_string());
            cx.notify();
        }
    }

    fn load_library(&mut self, cx: &mut Context<Self>) {
        self.shared.cancel_bulk_delete();
        let Some(channel_id) = self.channel_id() else {
            return;
        };
        self.shared.invalidate_library_generation();
        self.shared.clear_edit();
        self.shared.selected.clear();
        let generation = self.shared.generation;
        self.shared.listing = Listing::Loading;
        cx.notify();
        let state = self.app.read(cx);
        let (demo, engine) = (state.mode.demo, state.engine.clone());
        let folder = self.shared.path.as_ref().map(|path| path.current().clone());
        let at_root = self
            .shared
            .path
            .as_ref()
            .is_none_or(|path| path.crumbs().len() == 1);
        if demo {
            self.load_demo_library(&channel_id, folder.is_none());
            return;
        }
        let Some(engine) = engine else {
            self.shared.listing =
                Listing::Failed(crate::i18n::tr("conversation.notice.not_connected"));
            return;
        };
        let receiver = runtime::spawn(async move {
            let (root, target) = match folder {
                Some(folder) => (None, folder),
                None => {
                    let root = engine.channel_library_root(&channel_id).await?;
                    let target = root.folder();
                    (Some(root), target)
                }
            };
            let entries = if at_root {
                engine
                    .channel_library_children(&channel_id, &target)
                    .await?
            } else {
                engine.library_children(&target).await?
            };
            Ok::<_, teams_core::Error>((root, entries))
        });
        cx.spawn(async move |this, cx| {
            let outcome = match receiver.await {
                Ok(Ok(loaded)) => Ok(loaded),
                Ok(Err(error)) => Err(short_error(&error)),
                Err(error) => Err(short_error(&error)),
            };
            this.update(cx, |this, cx| {
                this.finish_library_load(generation, outcome, cx)
            })
            .ok();
        })
        .detach();
    }

    fn finish_library_load(
        &mut self,
        generation: u64,
        outcome: Result<(Option<DriveEntry>, Vec<DriveEntry>), String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.shared.generation {
            return;
        }
        match outcome {
            Ok((root, entries)) => {
                if let Some(root) = root {
                    self.shared.path = Some(LibraryPath::new(Crumb {
                        name: root.name.clone(),
                        folder: root.folder(),
                        web_url: root.web_url,
                    }));
                }
                self.shared.listing = Listing::Ready(sorted_entries(entries));
                self.shared.listed_at = Some(Instant::now());
            }
            Err(reason) => self.shared.listing = Listing::Failed(reason),
        }
        cx.notify();
    }

    fn load_demo_library(&mut self, channel_id: &str, at_root: bool) {
        if at_root {
            let name = self
                .current
                .as_ref()
                .map(|current| current.title.clone())
                .unwrap_or_default();
            let root = self.demo_library.root(channel_id, &name);
            self.shared.path = Some(LibraryPath::new(Crumb {
                name: root.name.clone(),
                folder: root.folder(),
                web_url: root.web_url,
            }));
        }
        let Some(path) = &self.shared.path else {
            return;
        };
        let entries = self.demo_library.children(&path.current().item_id);
        self.shared.listing = Listing::Ready(sorted_entries(entries));
    }

    fn toggle_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.app.read(cx).mode.read_only || self.shared.mutation_running.is_some() {
            return;
        }
        if self.shared.new_folder_open {
            self.close_new_folder(cx);
            return;
        }
        self.open_name_input(None, window, cx);
    }

    fn open_name_input(
        &mut self,
        entry: Option<DriveEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.shared.clear_edit();
        let name = entry
            .as_ref()
            .map(|entry| split_extension(entry).0.to_owned())
            .unwrap_or_default();
        self.shared.rename_entry = entry;
        let input = match &self.new_folder_input {
            Some(input) => input.clone(),
            None => {
                let input = localized_input(|| tr(NEW_FOLDER_PLACEHOLDER), window, cx);
                let subscription = cx.subscribe_in(&input, window, Self::on_new_folder_event);
                self._subscriptions.push(subscription);
                self.new_folder_input = Some(input.clone());
                input
            }
        };
        input.update(cx, |input, cx| {
            input.set_value(name, window, cx);
            input.focus(window, cx);
        });
        self.shared.new_folder_open = true;
        cx.notify();
    }

    fn on_new_folder_event(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, InputEvent::PressEnter { .. }) {
            self.create_folder(cx);
        }
    }

    pub(super) fn close_new_folder(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.shared.new_folder_open {
            return false;
        }
        self.shared.clear_edit();
        cx.notify();
        true
    }

    fn create_folder(&mut self, cx: &mut Context<Self>) {
        if !self.shared.new_folder_open
            || self.app.read(cx).mode.read_only
            || self.pane != ChannelPane::Shared
            || self.shared.scope != SharedScope::Library
        {
            return;
        }
        let Some(input) = self.new_folder_input.clone() else {
            return;
        };
        let name = input.read(cx).value().trim().to_owned();
        let Some(parent) = self.shared.path.as_ref().map(|path| path.current().clone()) else {
            return;
        };
        if name.is_empty() {
            return;
        }
        if let Some(entry) = self.shared.rename_entry.clone() {
            if !self.library_mutation_allowed(cx) {
                return;
            }
            let name = format!("{name}{}", split_extension(&entry).1);
            if name == entry.name {
                self.shared.clear_edit();
                cx.notify();
            } else {
                self.shared.clear_edit();
                self.change_library_item(entry, Some(name), cx);
            }
            return;
        }
        self.shared.new_folder_open = false;
        let state = self.app.read(cx);
        let (demo, engine) = (state.mode.demo, state.engine.clone());
        if demo {
            self.demo_library.create_folder(&parent.item_id, &name);
            self.load_library(cx);
            return;
        }
        let Some(engine) = engine else {
            return;
        };
        self.shared.creations_running += 1;
        cx.notify();
        let target = parent.clone();
        let receiver =
            runtime::spawn(async move { engine.create_library_folder(&target, &name).await });
        cx.spawn(async move |this, cx| {
            let outcome = match receiver.await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(error)) => Err(short_error(&error)),
                Err(error) => Err(short_error(&error)),
            };
            this.update(cx, |this, cx| {
                this.shared.creations_running = this.shared.creations_running.saturating_sub(1);
                this.finish_change(
                    &parent,
                    outcome,
                    &crate::i18n::tr("conversation.notice.folder_not_created"),
                    cx,
                )
            })
            .ok();
        })
        .detach();
    }

    fn library_mutation_allowed(&self, cx: &App) -> bool {
        self.pane == ChannelPane::Shared
            && self.shared.scope == SharedScope::Library
            && self.channel_id().is_some()
            && !self.app.read(cx).mode.read_only
            && self.shared.mutation_running.is_none()
            && self.shared.uploads_running == 0
            && self.shared.creations_running == 0
            && matches!(&self.shared.listing, Listing::Ready(_))
    }

    fn bulk_delete_plan(&self, generation: u64, cx: &App) -> Option<BulkDeletePlan> {
        if self.covered || !self.library_mutation_allowed(cx) {
            return None;
        }
        let state = self.app.read(cx);
        if !state.shown || (!state.mode.demo && state.engine.is_none()) {
            return None;
        }
        Some(BulkDeletePlan {
            conversation: self.conversation_id()?,
            folder: self.shared.path.as_ref()?.current().clone(),
            generation,
            org_epoch: state.org_visibility_epoch(),
            files: self.shared.selected_mutable_files(generation)?,
            demo: state.mode.demo,
            engine: state.engine.as_ref().map(Arc::downgrade),
        })
    }

    pub(super) fn cancel_bulk_delete_if_session_changed(&mut self, cx: &App) {
        let state = self.app.read(cx);
        if self
            .shared
            .message_cache
            .context
            .as_ref()
            .is_some_and(|(_, epoch)| {
                *epoch != state.org_visibility_epoch()
                    || !self.shared.message_cache.matches_store(&state.store)
            })
        {
            self.shared.message_cache = MessageCache::default();
            self.shared.set_items(Vec::new());
            self.shared.message_generation += 1;
            self.shared.initial_generation += 1;
        }
        if self
            .shared
            .message_cache
            .remote
            .context
            .as_ref()
            .is_some_and(|context| !self.remote_history_context_current(context, cx))
        {
            self.shared.cancel_remote_message_history();
            self.shared.message_generation += 1;
        }
        if self
            .shared
            .access_overview
            .as_ref()
            .is_some_and(|panel| !self.access_panel_current(panel, cx))
        {
            self.shared.access_overview = None;
        }
        let Some(batch) = self.shared.bulk_delete_cancel.as_ref() else {
            return;
        };
        let state = self.app.read(cx);
        let same_engine = state.engine.as_ref().is_some_and(|current| {
            batch
                .engine
                .upgrade()
                .is_some_and(|previous| Arc::ptr_eq(&previous, current))
        });
        if !same_engine || state.mode.read_only || state.mode.demo {
            self.shared.cancel_bulk_delete();
        }
    }

    fn bulk_delete_context_matches(&self, plan: &BulkDeletePlan, cx: &App) -> bool {
        let state = self.app.read(cx);
        !self.covered
            && state.shown
            && state.org_visibility_epoch() == plan.org_epoch
            && self.conversation_id().as_deref() == Some(plan.conversation.as_str())
            && self.shared_active()
            && self.shared.scope == SharedScope::Library
            && self
                .shared
                .path
                .as_ref()
                .is_some_and(|path| path.current() == &plan.folder)
            && !state.mode.read_only
            && state.mode.demo == plan.demo
            && match (&plan.engine, &state.engine) {
                (Some(previous), Some(current)) => previous
                    .upgrade()
                    .is_some_and(|previous| Arc::ptr_eq(&previous, current)),
                (None, None) => plan.demo,
                _ => false,
            }
    }

    fn bulk_delete_report(
        &mut self,
        confirmed: usize,
        total: usize,
        stopped: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let result = tr_with(
            "shared_tab.bulk_delete_result",
            &[
                ("count", &confirmed.to_string()),
                ("total", &total.to_string()),
            ],
        );
        let result = match stopped {
            Some(reason) => format!("{result} {reason}"),
            None => result,
        };
        self.app
            .update(cx, |state, cx| state.raise_notice(result, None, cx));
    }

    fn start_bulk_delete(&mut self, plan: BulkDeletePlan, cx: &mut Context<Self>) {
        if !self.bulk_delete_context_matches(&plan, cx)
            || !self.library_mutation_allowed(cx)
            || self.shared.selected_mutable_files(plan.generation).as_ref() != Some(&plan.files)
        {
            self.show_notice(&tr("shared_tab.item_changed"), cx);
            return;
        }
        let total = plan.files.len();
        if plan.demo {
            let mut confirmed = 0;
            let mut stopped = None;
            for entry in &plan.files {
                if !self
                    .demo_library
                    .children(&plan.folder.item_id)
                    .iter()
                    .any(|current| current == entry && !current.is_folder())
                {
                    stopped = Some(tr("shared_tab.item_changed"));
                    break;
                }
                if !self
                    .demo_library
                    .delete_item(&plan.folder.item_id, &entry.id)
                {
                    stopped = Some(tr("shared_tab.change_failed"));
                    break;
                }
                confirmed += 1;
            }
            self.bulk_delete_report(confirmed, total, stopped, cx);
            self.load_library(cx);
            return;
        }
        let Some(engine) = plan.engine.as_ref().and_then(Weak::upgrade) else {
            self.show_notice(&tr("conversation.notice.not_connected"), cx);
            return;
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        if !self.app.update(cx, |state, _| {
            state.register_org_leave_cancellation(plan.org_epoch, &cancelled)
        }) {
            self.show_notice(&tr("shared_tab.item_changed"), cx);
            return;
        }
        self.shared.invalidate_library_generation();
        let operation = self.shared.generation;
        self.shared.mutation_running = Some(operation);
        self.shared.bulk_delete_cancel = Some(BulkDeleteCancellation {
            flag: cancelled.clone(),
            engine: Arc::downgrade(&engine),
        });
        self.shared.bulk_delete_progress = Some((0, total));
        self.shared.selected.clear();
        self.shared.clear_edit();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut confirmed = 0;
            let mut stopped = None;
            for entry in &plan.files {
                let active = this
                    .update(cx, |this, cx| {
                        this.shared.mutation_running == Some(operation)
                            && this.shared.generation == operation
                            && this.bulk_delete_context_matches(&plan, cx)
                            && !cancelled.load(Ordering::Acquire)
                    })
                    .unwrap_or(false);
                if !active {
                    stopped = Some(tr("shared_tab.bulk_delete_cancelled"));
                    break;
                }
                let (engine, folder, entry, cancelled) = (
                    engine.clone(),
                    plan.folder.clone(),
                    entry.clone(),
                    cancelled.clone(),
                );
                let receiver = runtime::spawn(async move {
                    engine
                        .delete_library_file_guarded(&folder, &entry, &cancelled)
                        .await
                });
                match receiver.await {
                    Ok(Ok(true)) => {
                        confirmed += 1;
                        this.update(cx, |this, cx| {
                            if this.shared.mutation_running == Some(operation)
                                && this.shared.bulk_delete_cancel.is_some()
                                && this.bulk_delete_context_matches(&plan, cx)
                            {
                                this.shared.bulk_delete_progress = Some((confirmed, total));
                                cx.notify();
                            }
                        })
                        .ok();
                    }
                    Ok(Ok(false)) => {
                        stopped = Some(tr("shared_tab.bulk_delete_cancelled"));
                        break;
                    }
                    Ok(Err(error)) => {
                        stopped = Some(library_mutation_error(&error));
                        break;
                    }
                    Err(_) => {
                        stopped = Some(tr("shared_tab.change_unconfirmed"));
                        break;
                    }
                }
            }
            this.update(cx, |this, cx| {
                if this.shared.mutation_running != Some(operation) {
                    return;
                }
                let refresh = this.shared.finish_bulk_delete(operation, &plan.folder);
                // Don't deliver an old account's result into a different session.
                let same_session = this
                    .app
                    .read(cx)
                    .engine
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &engine));
                if same_session {
                    this.bulk_delete_report(confirmed, total, stopped, cx);
                }
                if same_session && refresh && this.channel_id().is_some() {
                    // The user may be in Messages (or another pane) while a
                    // submitted DELETE settles. Refresh the cached library
                    // without changing the current pane or Messages filter.
                    this.load_library(cx);
                } else {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn change_library_item(
        &mut self,
        entry: DriveEntry,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let folder = self.shared.path.as_ref().map(|path| path.current().clone());
        let Some(folder) = folder
            .filter(|folder| self.library_mutation_allowed(cx) && entry.can_modify_in(folder))
        else {
            self.app.update(cx, |state, cx| {
                state.raise_notice(tr("shared_tab.item_changed"), None, cx)
            });
            return;
        };
        let state = self.app.read(cx);
        let (demo, engine) = (state.mode.demo, state.engine.clone());
        if demo {
            let succeeded = match name {
                Some(name) => self
                    .demo_library
                    .rename_item(&folder.item_id, &entry.id, &name),
                None => self.demo_library.delete_item(&folder.item_id, &entry.id),
            };
            if !succeeded {
                self.notice = Some(tr("shared_tab.change_failed"));
            }
            self.load_library(cx);
            return;
        }
        let Some(engine) = engine else {
            self.notice = Some(tr("conversation.notice.not_connected"));
            cx.notify();
            return;
        };
        self.shared.invalidate_library_generation();
        let operation = self.shared.generation;
        self.shared.mutation_running = Some(operation);
        self.shared.clear_edit();
        cx.notify();
        let changed_folder = entry.is_folder().then(|| entry.folder());
        let target = folder.clone();
        let receiver = runtime::spawn(async move {
            engine
                .change_library_item(&target, &entry, name.as_deref())
                .await
        });
        cx.spawn(async move |this, cx| {
            let outcome = match receiver.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(library_mutation_error(&error)),
                Err(_) => Err(tr("shared_tab.change_unconfirmed")),
            };
            this.update(cx, |this, cx| {
                if let Err(reason) = outcome {
                    this.app
                        .update(cx, |state, cx| state.raise_notice(reason, None, cx));
                }
                // A user can navigate while Graph is working. Return from the changed
                // subtree to its parent, even if the outcome is uncertain; a breadcrumb
                // or cached listing from before the operation is no longer authoritative.
                if this
                    .shared
                    .finish_mutation(operation, &folder, changed_folder.as_ref())
                    && this.channel_id().is_some()
                {
                    this.load_library(cx);
                } else {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn finish_change(
        &mut self,
        folder: &DriveFolder,
        outcome: Result<(), String>,
        failure: &str,
        cx: &mut Context<Self>,
    ) {
        if let Err(reason) = outcome {
            self.notice = Some(format!("{failure}: {reason}"));
        }
        let still_open = self
            .shared
            .path
            .as_ref()
            .is_some_and(|path| path.current() == folder);
        if still_open {
            self.load_library(cx);
        } else {
            cx.notify();
        }
    }

    fn pick_upload(&mut self, cx: &mut Context<Self>) {
        if self.shared.mutation_running.is_some() || self.app.read(cx).mode.read_only {
            return;
        }
        let Some(target) = self.shared.path.as_ref().map(|path| path.current().clone()) else {
            return;
        };
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                this.update(cx, |this, cx| {
                    let still_current = this
                        .shared
                        .path
                        .as_ref()
                        .is_some_and(|path| path.current() == &target);
                    if still_current {
                        this.upload_paths(paths, cx);
                    } else {
                        this.app.update(cx, |state, cx| {
                            state.raise_notice(tr("shared_tab.item_changed"), None, cx)
                        });
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    pub(super) fn upload_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        // A drop or a previously opened file picker can bypass the row
        // command dispatcher. Never start a new upload behind this panel.
        if self.access_overview_active(cx) {
            self.show_notice(&tr("shared_tab.access_upload_blocked"), cx);
            return;
        }
        if self.shared.mutation_running.is_some() {
            self.app.update(cx, |state, cx| {
                state.raise_notice(tr("shared_tab.change_running"), None, cx)
            });
            return;
        }
        if self.app.read(cx).mode.read_only {
            self.app.update(cx, |state, cx| {
                state.raise_notice(
                    tr("conversation.notice.read_only_nothing_changed"),
                    None,
                    cx,
                )
            });
            return;
        }
        if self.pane != ChannelPane::Shared || self.shared.scope != SharedScope::Library {
            return;
        }
        let Some(folder) = self.shared.path.as_ref().map(|path| path.current().clone()) else {
            return;
        };
        let state = self.app.read(cx);
        let (demo, engine) = (state.mode.demo, state.engine.clone());
        for path in paths {
            self.shared.uploads_running += 1;
            let (folder, engine) = (folder.clone(), engine.clone());
            cx.spawn(async move |this, cx| {
                let name = display_name(&path);
                let loaded = cx
                    .background_executor()
                    .spawn(async move { read_attachment(&path) })
                    .await;
                let outcome = match loaded {
                    Err(reason) => Err(reason),
                    Ok(file) if demo => {
                        let size = file.bytes.len() as u64;
                        let (folder_id, file_name) = (folder.item_id.clone(), name.clone());
                        this.update(cx, |this, _| {
                            this.demo_library.add_file(&folder_id, &file_name, size);
                        })
                        .ok();
                        Ok(())
                    }
                    Ok(file) => match engine {
                        None => Err(crate::i18n::tr("conversation.notice.not_connected")),
                        Some(engine) => {
                            let (target, file_name) = (folder.clone(), name.clone());
                            let receiver = runtime::spawn(async move {
                                engine
                                    .upload_to_library(&target, &file_name, &file.bytes, |_| {})
                                    .await
                            });
                            match receiver.await {
                                Ok(Ok(_)) => Ok(()),
                                Ok(Err(error)) => Err(short_error(&error)),
                                Err(error) => Err(short_error(&error)),
                            }
                        }
                    },
                };
                this.update(cx, |this, cx| {
                    this.shared.uploads_running = this.shared.uploads_running.saturating_sub(1);
                    let failure = tr_with("conversation.shared.not_uploaded", &[("name", &name)]);
                    if this.shared.uploads_running == 0 || outcome.is_err() {
                        this.finish_change(&folder, outcome, &failure, cx);
                    } else {
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }
}

/// A file keeps its extension when it is renamed, as in Teams: without it nothing opens the file.
fn split_extension(entry: &DriveEntry) -> (&str, &str) {
    match entry.name.rfind('.') {
        Some(dot) if dot > 0 && !entry.is_folder() => entry.name.split_at(dot),
        _ => (&entry.name, ""),
    }
}

fn confirm_delete(
    view: Entity<ConversationView>,
    entry: DriveEntry,
    window: &mut Window,
    cx: &mut App,
) {
    let title = tr_with("shared_tab.delete_title", &[("name", &entry.name)]);
    let body = tr("shared_tab.delete_body");
    window.open_alert_dialog(cx, move |alert, _, _| {
        let (view, entry) = (view.clone(), entry.clone());
        let cancel = Button::new("library-cancel-delete")
            .label(tr("common.cancel"))
            .on_click(|_, window, cx| window.close_dialog(cx));
        let confirm = Button::new("library-confirm-delete")
            .label(tr("common.delete"))
            .danger()
            .on_click(move |_, window, cx| {
                window.close_dialog(cx);
                view.update(cx, |view, cx| {
                    view.change_library_item(entry.clone(), None, cx)
                });
            });
        alert
            .title(title.clone())
            .description(body.clone())
            .footer(DialogFooter::new().child(cancel).child(confirm))
            .on_ok(|_, _, _| false)
    });
}

fn confirm_bulk_delete(
    view: Entity<ConversationView>,
    plan: BulkDeletePlan,
    window: &mut Window,
    cx: &mut App,
) {
    let title = format!("{} ({})?", tr("common.delete"), plan.files.len());
    let body = tr("shared_tab.bulk_delete_body");
    window.open_alert_dialog(cx, move |alert, _, _| {
        let (view, plan) = (view.clone(), plan.clone());
        let cancel = Button::new("library-cancel-bulk-delete")
            .label(tr("common.cancel"))
            .on_click(|_, window, cx| window.close_dialog(cx));
        let confirm = Button::new("library-confirm-bulk-delete")
            .label(tr("common.delete"))
            .danger()
            .on_click(move |_, window, cx| {
                window.close_dialog(cx);
                view.update(cx, |view, cx| view.start_bulk_delete(plan.clone(), cx));
            });
        alert
            .title(title.clone())
            .description(body.clone())
            .footer(DialogFooter::new().child(cancel).child(confirm))
            .on_ok(|_, _, _| false)
    });
}

fn access_overview_error_key(error: AccessOverviewError) -> &'static str {
    match error {
        AccessOverviewError::Denied | AccessOverviewError::Unauthorized => {
            "shared_tab.access_denied"
        }
        AccessOverviewError::Changed | AccessOverviewError::Stopped => "shared_tab.access_changed",
        AccessOverviewError::Limit => "shared_tab.access_limit",
        _ => "shared_tab.access_unavailable",
    }
}

fn demo_access_overview() -> LibraryAccessOverview {
    LibraryAccessOverview {
        permissions: vec![
            AccessPermission {
                roles: vec![AccessRole::Read],
                principals: vec![AccessPrincipal {
                    kind: AccessPrincipalKind::Person,
                    display_name: Some("Alex Demo".into()),
                }],
                link: None,
                origin: AccessOrigin::Unknown,
            },
            AccessPermission {
                roles: vec![AccessRole::Write],
                principals: vec![AccessPrincipal {
                    kind: AccessPrincipalKind::Group,
                    display_name: Some("Project Demo Team".into()),
                }],
                link: None,
                origin: AccessOrigin::Unknown,
            },
            AccessPermission {
                roles: vec![AccessRole::Read],
                principals: vec![],
                link: Some(AccessLink {
                    scope: AccessLinkScope::Organization,
                    kind: AccessLinkType::View,
                    prevents_download: Some(true),
                }),
                origin: AccessOrigin::Unknown,
            },
            AccessPermission {
                roles: vec![AccessRole::Unknown],
                principals: vec![],
                link: None,
                origin: AccessOrigin::Unknown,
            },
        ],
    }
}

fn library_mutation_error(error: &teams_core::Error) -> String {
    tr(library_mutation_error_key(error))
}

fn library_mutation_error_key(error: &teams_core::Error) -> &'static str {
    match error {
        teams_core::Error::Graph(graph::Error::Session(session::Error::WriteInterrupted(_))) => {
            "shared_tab.change_unconfirmed"
        }
        teams_core::Error::Graph(graph::Error::Session(session::Error::Api {
            status,
            body,
            ..
        })) => {
            let code = body
                .pointer("/error/code")
                .and_then(serde_json::Value::as_str);
            match (*status, code) {
                (0 | 408 | 500..=599, _) => "shared_tab.change_unconfirmed",
                (423, _) | (_, Some("resourceLocked" | "locked")) => "shared_tab.item_locked",
                (401 | 403, _) | (_, Some("accessDenied")) => "shared_tab.permission_denied",
                (404 | 412, _) => "shared_tab.item_changed",
                (409, _) => "shared_tab.name_conflict",
                _ => "shared_tab.change_failed",
            }
        }
        teams_core::Error::Graph(graph::Error::LibraryItemChanged) => "shared_tab.item_changed",
        teams_core::Error::Graph(graph::Error::LibraryMutationUnconfirmed) => {
            "shared_tab.change_unconfirmed"
        }
        _ => "shared_tab.change_failed",
    }
}

fn posts_label_of(kind: ChannelKind) -> String {
    match kind {
        ChannelKind::Threads => tr("conversation.header.conversation"),
        ChannelKind::Posts => tr("conversation.tab.posts"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use crate::sidebar_model::ChannelKind;
    use crate::views::shared_tab::SharedCommand;

    use super::{DriveEntry, Listing, SharedState, sorted_entries};
    use crate::demo_library::DemoLibrary;

    #[test]
    fn shared_message_actions_reject_stale_hidden_and_replaced_rows() {
        use super::{MessageFilter, SharedContent, SharedItem, SharedScope};
        let item = |id: &str, url: &str| SharedItem {
            message_id: id.into(),
            author: "Test".into(),
            post_label: String::new(),
            created_at: chrono::Utc::now(),
            content: SharedContent::Link(url.into()),
        };
        let mut state = SharedState {
            scope: SharedScope::Messages,
            ..Default::default()
        };
        let first = item("one", "https://example.com/first");
        let second = item("two", "https://example.com/second");
        state.set_items(vec![first.clone(), second.clone()]);
        let initial = state.message_generation;
        assert_eq!(state.message_item(0, initial), Some(&first));
        state.set_items(vec![first.clone(), second.clone()]);
        assert_eq!(state.message_generation, initial);
        state.set_query("second".into());
        assert!(state.message_item(0, initial).is_none());
        let filtered = state.message_generation;
        assert!(state.message_item(0, filtered).is_none());
        assert_eq!(state.message_item(1, filtered), Some(&second));
        state.set_filter(MessageFilter::Files);
        assert!(state.message_item(1, filtered).is_none());
        assert!(state.message_item(1, state.message_generation).is_none());
        state.set_filter(MessageFilter::All);
        state.close_search();
        let before_refresh = state.message_generation;
        state.set_items(vec![second.clone(), first.clone()]);
        assert!(state.message_item(0, before_refresh).is_none());
        assert_eq!(
            state.message_item(0, state.message_generation),
            Some(&second)
        );
        state.scope = SharedScope::Library;
        assert!(state.message_item(0, state.message_generation).is_none());
    }

    fn library() -> SharedState {
        let mut demo = DemoLibrary::default();
        let root = demo.root("channel", "General");
        SharedState {
            listing: Listing::Ready(sorted_entries(demo.children(&root.id))),
            ..Default::default()
        }
    }

    #[test]
    fn bulk_delete_selection_requires_exact_current_writable_files() {
        let mut demo = DemoLibrary::default();
        let root = demo.root("channel", "General");
        let mut entries = demo.children(&root.id);
        let file = entries.iter().find(|e| !e.is_folder()).unwrap().clone();
        let folder = entries.iter().find(|e| e.is_folder()).unwrap().clone();
        entries = vec![file.clone(), folder];
        let mut state = SharedState {
            listing: Listing::Ready(entries),
            path: Some(super::LibraryPath::new(super::Crumb {
                name: root.name.clone(),
                folder: root.folder(),
                web_url: root.web_url.clone(),
            })),
            ..Default::default()
        };
        state.selected.insert(0);
        assert_eq!(state.selected_mutable_files(0), Some(vec![file.clone()]));
        state.selected.insert(1);
        assert!(state.selected_mutable_files(0).is_none());
        state.selected.remove(&1);
        state.set_query("not-a-match".into());
        state.selected.insert(0);
        assert!(state.selected_mutable_files(state.generation).is_none());
        state.close_search();
        state.selected.insert(0);
        let Listing::Ready(entries) = &mut state.listing else {
            unreachable!()
        };
        entries[0].e_tag = None;
        assert!(state.selected_mutable_files(state.generation).is_none());
    }

    #[test]
    fn bulk_delete_context_changes_cancel_the_pending_batch() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let mut state = library();
        let token = Arc::new(AtomicBool::new(false));
        state.bulk_delete_cancel = Some(super::BulkDeleteCancellation {
            flag: token.clone(),
            engine: super::Weak::new(),
        });
        state.set_query("changed".into());
        assert!(token.load(Ordering::Acquire));
        let next = Arc::new(AtomicBool::new(false));
        state.bulk_delete_cancel = Some(super::BulkDeleteCancellation {
            flag: next.clone(),
            engine: super::Weak::new(),
        });
        drop(state);
        assert!(next.load(Ordering::Acquire));
    }

    #[test]
    fn bulk_delete_completion_refreshes_cached_folder_without_clearing_messages_filter() {
        let mut demo = DemoLibrary::default();
        let root = demo.root("channel", "General");
        let parent = root.folder();
        let mut state = SharedState {
            scope: super::SharedScope::Messages,
            query: "message filter".into(),
            path: Some(super::LibraryPath::new(super::Crumb {
                name: root.name.clone(),
                folder: parent.clone(),
                web_url: root.web_url.clone(),
            })),
            mutation_running: Some(42),
            ..Default::default()
        };
        assert!(!state.finish_bulk_delete(41, &parent));
        assert_eq!(state.mutation_running, Some(42));
        assert!(
            state.finish_bulk_delete(42, &parent),
            "matching cached folder must refresh off-pane"
        );
        assert_eq!(state.scope, super::SharedScope::Messages);
        assert_eq!(state.query, "message filter");
        assert!(state.mutation_running.is_none());
        state.mutation_running = Some(43);
        state.path = None;
        assert!(
            state.finish_bulk_delete(43, &parent),
            "pending root load must be invalidated"
        );
        state.mutation_running = Some(44);
        let other = demo.root("other", "Other");
        state.path = Some(super::LibraryPath::new(super::Crumb {
            name: other.name.clone(),
            folder: other.folder(),
            web_url: other.web_url.clone(),
        }));
        assert!(!state.finish_bulk_delete(44, &parent));
        assert_eq!(state.query, "message filter");
    }

    #[gpui_kit::test]
    fn bulk_delete_leaving_selection_or_engine_event_cancels_pending_token(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{ChannelPane, ConversationView};
        use crate::app_state::{AppEvent, AppState, Mode, Selection};
        use gpui_kit::{AppContext as _, WindowOptions};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use store::Store;

        cx.update(gpui_kit::init);
        let store = Arc::new(Store::open_in_memory().unwrap());
        crate::demo::seed(&store);
        let (handle, view) = cx.update(|cx| {
            let app = cx.new(|_| {
                let mut state = AppState::new(
                    store,
                    Mode {
                        demo: true,
                        ..Default::default()
                    },
                );
                state.sidebar.teams = state.store.sidebar().unwrap().teams;
                state.selection = Some(Selection::Channel("demo-channel-1-1".into()));
                state
            });
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ConversationView::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.select_pane(ChannelPane::Shared, cx);
                let token = Arc::new(AtomicBool::new(false));
                view.shared.bulk_delete_cancel = Some(super::BulkDeleteCancellation {
                    flag: token.clone(),
                    engine: super::Weak::new(),
                });
                let app = view.app.clone();
                app.update(cx, |state, _| state.selection = None);
                view.on_app_event(&app, &AppEvent::Selection, window, cx);
                assert!(token.load(Ordering::Acquire));

                let next = Arc::new(AtomicBool::new(false));
                view.shared.bulk_delete_cancel = Some(super::BulkDeleteCancellation {
                    flag: next.clone(),
                    engine: super::Weak::new(),
                });
                view.enter_draft(window, cx);
                assert!(next.load(Ordering::Acquire));

                let changed = Arc::new(AtomicBool::new(false));
                view.shared.bulk_delete_cancel = Some(super::BulkDeleteCancellation {
                    flag: changed.clone(),
                    engine: super::Weak::new(),
                });
                view.on_app_event(&app, &AppEvent::EngineReady, window, cx);
                assert!(changed.load(Ordering::Acquire));
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn bulk_delete_demo_rejects_stale_selection_then_deletes_only_confirmed_files(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{ChannelPane, ConversationView};
        use crate::app_state::{AppState, Mode, Selection};
        use gpui_kit::{AppContext as _, WindowOptions};
        use std::sync::Arc;
        use store::Store;

        cx.update(gpui_kit::init);
        let store = Arc::new(Store::open_in_memory().unwrap());
        crate::demo::seed(&store);
        let (handle, view) = cx.update(|cx| {
            let app = cx.new(|_| {
                let mut state = AppState::new(
                    store,
                    Mode {
                        demo: true,
                        ..Default::default()
                    },
                );
                state.sidebar.teams = state.store.sidebar().unwrap().teams;
                state.selection = Some(Selection::Channel("demo-channel-1-1".into()));
                state
            });
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ConversationView::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |_, _, cx| {
            view.update(cx, |view, cx| {
                view.select_pane(ChannelPane::Shared, cx);
                let Listing::Ready(entries) = &view.shared.listing else {
                    panic!("demo listing is not ready")
                };
                let selected: Vec<_> = entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| !entry.is_folder())
                    .take(3)
                    .map(|(index, _)| index)
                    .collect();
                assert_eq!(selected.len(), 3);
                let original = entries.clone();
                view.shared.select_file(selected[0], true);
                view.shared.select_file(selected[1], true);
                let stale = view.bulk_delete_plan(view.shared.generation, cx).unwrap();
                // Another selection of the same size is not the confirmed selection.
                view.shared.select_file(selected[1], false);
                view.shared.select_file(selected[2], true);
                view.start_bulk_delete(stale, cx);
                let Listing::Ready(after_stale) = &view.shared.listing else {
                    panic!("demo listing is not ready")
                };
                assert_eq!(after_stale, &original);
                let pre_cover = view.bulk_delete_plan(view.shared.generation, cx).unwrap();
                view.set_covered(true, cx);
                view.set_covered(false, cx);
                view.start_bulk_delete(pre_cover, cx);
                let Listing::Ready(after_cover) = &view.shared.listing else {
                    panic!("demo listing is not ready");
                };
                assert_eq!(after_cover, &original);
                // Leaving and immediately returning to an org cannot revive a
                // confirmation from its earlier foreground epoch, even without rendering.
                let before_org_switch = view.bulk_delete_plan(view.shared.generation, cx).unwrap();
                let app = view.app.clone();
                app.update(cx, |state, cx| state.set_shown(false, cx));
                assert!(view.bulk_delete_plan(view.shared.generation, cx).is_none());
                assert!(!view.bulk_delete_context_matches(&before_org_switch, cx));
                app.update(cx, |state, cx| state.set_shown(true, cx));
                assert!(!view.bulk_delete_context_matches(&before_org_switch, cx));
                view.start_bulk_delete(before_org_switch, cx);
                let Listing::Ready(after_org_switch) = &view.shared.listing else {
                    panic!("demo listing is not ready");
                };
                assert_eq!(after_org_switch, &original);
                let valid = view.bulk_delete_plan(view.shared.generation, cx).unwrap();
                let deleted_ids: Vec<_> =
                    valid.files.iter().map(|entry| entry.id.clone()).collect();
                view.start_bulk_delete(valid, cx);
                let Listing::Ready(after_delete) = &view.shared.listing else {
                    panic!("demo listing is not ready")
                };
                assert_eq!(after_delete.len(), original.len() - 2);
                for entry in &original {
                    assert_eq!(
                        after_delete.iter().any(|current| current.id == entry.id),
                        !deleted_ids.contains(&entry.id)
                    );
                }
            });
        })
        .unwrap();
    }

    #[tokio::test]
    async fn folder_archive_pending_owner_releases_permit_and_rejects_stale_handoffs() {
        use super::{PendingFolderArchive, SharedState};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let flag = Arc::new(AtomicBool::new(false));
        let mut state = SharedState::default();
        let aborted = tokio::spawn(std::future::pending::<()>());
        state.pending_folder_archive = Some(PendingFolderArchive {
            flag: flag.clone(),
            permit: Some(semaphore.clone().try_acquire_owned().unwrap()),
            preparation: Some(aborted.abort_handle()),
        });
        assert!(semaphore.clone().try_acquire_owned().is_err());
        state.invalidate_library_generation();
        assert!(flag.load(Ordering::Acquire));
        assert!(aborted.await.unwrap_err().is_cancelled());
        let successor = Arc::new(AtomicBool::new(false));
        state.pending_folder_archive = Some(PendingFolderArchive {
            flag: successor.clone(),
            permit: Some(semaphore.clone().try_acquire_owned().unwrap()),
            preparation: None,
        });
        state.cancel_folder_archive_preparation(&flag);
        assert!(state.take_folder_archive_permit(&flag).is_none());
        assert!(!successor.load(Ordering::Acquire));
        let confirmed = state.take_folder_archive_permit(&successor).unwrap();
        assert!(!successor.load(Ordering::Acquire));
        assert!(semaphore.clone().try_acquire_owned().is_err());
        // Cover or navigation after confirmation must not cancel the
        // AppState-owned download or release its still-held permit.
        state.invalidate_library_generation();
        assert!(!successor.load(Ordering::Acquire));
        assert!(semaphore.clone().try_acquire_owned().is_err());
        drop(confirmed);
        assert!(semaphore.clone().try_acquire_owned().is_ok());
    }

    #[gpui_kit::test]
    fn shared_cache_expands_paginates_and_rejects_stale_rows(cx: &mut gpui_kit::TestAppContext) {
        use super::{
            ChannelPane, ConversationView, INITIAL_SHARED_CACHE_LIMIT, MessageFilter,
            SHARED_CACHE_STEP, SharedScope,
        };
        use crate::app_state::{AppState, Mode, Selection};
        use gpui_kit::{AppContext as _, WindowOptions};
        use std::sync::Arc;
        use store::{MessageRecord, Store};
        cx.update(gpui_kit::init);
        let store = Arc::new(Store::open_in_memory().unwrap());
        crate::demo::seed(&store);
        let timestamp = chrono::Utc::now() + chrono::Duration::days(1);
        let records = (0..=INITIAL_SHARED_CACHE_LIMIT).map(|i| {
            let name = if i == 0 { Some("Older-only.docx".to_owned()) }
                else if i > INITIAL_SHARED_CACHE_LIMIT - 201 { Some(format!("CachePage-{i:05}.docx")) }
                else { None };
            MessageRecord {
                conversation_id: "demo-channel-1-1".into(),
                message_id: format!("cache-test-{i:05}"),
                reply_to_id: None, sender_id: None, sender_name: Some("Synthetic".into()),
                created_at: timestamp, edited_at: None, deleted: false, body_html: "<p>Message</p>".into(),
                attachments_json: name.map(|name| format!(r#"[{{"content_type":"reference","name":"{name}","url":"https://x/{name}","text":null,"size":10}}]"#)).unwrap_or_else(|| "[]".into()),
                reactions_json: "[]".into(), mentions_json: "[]".into(), sender_application_id: None,
                links_json: "[]".into(), subject: None, call_event_json: None, importance: Default::default(),
            }
        }).collect::<Vec<_>>();
        store.upsert_messages(&records).unwrap();
        let (handle, view) = cx.update(|cx| {
            let app = cx.new(|_| {
                let mut state = AppState::new(
                    store,
                    Mode {
                        demo: true,
                        read_only: true,
                        ..Default::default()
                    },
                );
                state.sidebar.teams = state.store.sidebar().unwrap().teams;
                state.selection = Some(Selection::Channel("demo-channel-1-1".into()));
                state
            });
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ConversationView::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.select_pane(ChannelPane::Shared, cx);
                view.run_shared(SharedCommand::Scope(SharedScope::Messages), window, cx);
                view.shared.set_filter(MessageFilter::Files);
                view.shared.set_query("Older-only".into());
                assert_eq!(
                    view.shared.message_cache.scanned,
                    INITIAL_SHARED_CACHE_LIMIT
                );
                assert!(view.shared.message_cache.expandable());
                assert_eq!(view.shared.message_page().matched, 0);
                let generation = view.shared.message_generation;
                let initial_generation = view.shared.initial_generation;
                assert!(view.shared.initial_item(0, initial_generation).is_some());
                view.run_shared(SharedCommand::ExpandMessageCache(generation), window, cx);
                assert!(view.shared.message_cache.pending.is_some());
                // A stale duplicate must not launch another scan.
                let marker = view.shared.message_cache.pending.clone().unwrap();
                view.run_shared(SharedCommand::ExpandMessageCache(generation), window, cx);
                assert!(Arc::ptr_eq(
                    view.shared.message_cache.pending.as_ref().unwrap(),
                    &marker
                ));
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                assert!(view.shared.message_cache.pending.is_none());
                assert_eq!(
                    view.shared.message_cache.limit,
                    INITIAL_SHARED_CACHE_LIMIT + SHARED_CACHE_STEP
                );
                let result = view.shared.message_page();
                assert_eq!(result.matched, 1);
                let old = result.groups[0].1[0];
                assert_eq!(view.shared.message_items()[old].name(), "Older-only.docx");
                assert!(
                    !view
                        .shared
                        .items
                        .iter()
                        .any(|item| item.name() == "Older-only.docx")
                );
                view.shared.set_query("CachePage-".into());
                let page = view.shared.message_page();
                assert_eq!(page.matched, 201);
                assert_eq!(page.pages, 2);
                let first = page.groups[0].1[0];
                let generation = view.shared.message_generation;
                assert!(
                    view.shared
                        .visible_message_item(first, generation)
                        .is_some()
                );
                view.run_shared(SharedCommand::MessagePage(1, generation), window, cx);
                assert_eq!(view.shared.message_page().page, 1);
                assert!(
                    view.shared
                        .visible_message_item(first, generation)
                        .is_none()
                );
                assert!(
                    view.shared
                        .visible_message_item(first, view.shared.message_generation)
                        .is_none()
                );
                let last = view.shared.message_page().groups[0].1[0];
                assert!(
                    view.shared
                        .visible_message_item(last, view.shared.message_generation)
                        .is_some()
                );
                let limit = view.shared.message_cache.limit;
                let old_initial_generation = view.shared.initial_generation;
                view.read_expanded_shared_cache(limit + SHARED_CACHE_STEP, cx);
                view.set_covered(true, cx);
                assert!(view.shared.message_cache.pending.is_none());
                assert!(
                    view.shared
                        .initial_item(0, old_initial_generation)
                        .is_none()
                );
                view.set_covered(false, cx);
                view.select_pane(ChannelPane::Posts, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(
                    view.shared.message_cache.limit,
                    INITIAL_SHARED_CACHE_LIMIT + SHARED_CACHE_STEP
                );
                view.select_pane(ChannelPane::Shared, cx);
                view.run_shared(SharedCommand::Scope(SharedScope::Messages), window, cx);
                let app = view.app.clone();
                app.update(cx, |state, cx| state.set_shown(false, cx));
                view.cancel_bulk_delete_if_session_changed(cx);
                assert!(!view.initial_message_cache_current(cx));
                app.update(cx, |state, cx| state.set_shown(true, cx));
                view.refresh_shared_after_visibility_change(cx);
                assert!(view.initial_message_cache_current(cx));
                assert_eq!(view.shared.message_cache.limit, INITIAL_SHARED_CACHE_LIMIT);
                assert!(view.shared.message_cache.expanded_items.is_none());
                assert!(view.shared.message_cache.expandable());
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn shared_remote_history_demo_is_explicit_idempotent_and_local(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{ChannelPane, ConversationView, MessageFilter, SharedScope};
        use crate::app_state::{AppState, Mode, Selection};
        use gpui_kit::{AppContext as _, WindowOptions};
        use std::sync::Arc;
        use store::Store;

        cx.update(gpui_kit::init);
        let store = Arc::new(Store::open_in_memory().unwrap());
        crate::demo::seed(&store);
        let channel = crate::demo::DEMO_SHARED_HISTORY_CHANNEL;
        let before = store.message_count(channel).unwrap();
        let normal = store.sync_state(channel).unwrap();
        let target = store.clone();
        let (handle, view) = cx.update(|cx| {
            let app = cx.new(|_| {
                let mut state = AppState::new(
                    target,
                    Mode {
                        demo: true,
                        read_only: true,
                        ..Default::default()
                    },
                );
                state.sidebar.teams = state.store.sidebar().unwrap().teams;
                state.selection = Some(Selection::Channel(channel.into()));
                state
            });
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ConversationView::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.select_pane(ChannelPane::Shared, cx);
                view.run_shared(SharedCommand::Scope(SharedScope::Messages), window, cx);
                assert_eq!(view.demo_remote_history_loaded(cx), Some(false));
                assert!(view.remote_history_work_context(cx).is_none());
                view.shared.set_filter(MessageFilter::Files);
                view.shared.set_query("Earlier-Release-Notes".into());
                assert_eq!(view.shared.message_page().matched, 0);
                let generation = view.shared.message_generation;
                view.run_shared(
                    SharedCommand::LoadRemoteHistory(generation.wrapping_add(1)),
                    window,
                    cx,
                );
                assert_eq!(store.message_count(channel).unwrap(), before);
                view.run_shared(SharedCommand::LoadRemoteHistory(generation), window, cx);
                assert_eq!(view.demo_remote_history_loaded(cx), Some(true));
                assert_eq!(view.shared.message_page().matched, 1);
                assert_eq!(store.message_count(channel).unwrap(), before + 2);
                assert_eq!(store.sync_state(channel).unwrap(), normal);
                let generation = view.shared.message_generation;
                view.run_shared(SharedCommand::LoadRemoteHistory(generation), window, cx);
                assert_eq!(store.message_count(channel).unwrap(), before + 2);
                view.run_shared(SharedCommand::Scope(SharedScope::Library), window, cx);
                assert_eq!(view.demo_remote_history_loaded(cx), None);
                view.run_shared(SharedCommand::Scope(SharedScope::Messages), window, cx);
                assert_eq!(view.demo_remote_history_loaded(cx), Some(true));
                // No demo simulation is enabled outside demo mode.
                view.app.update(cx, |state, _| state.mode.demo = false);
                assert!(view.demo_remote_history_context(cx).is_none());
                view.app.update(cx, |state, _| state.mode.demo = true);
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn shared_remote_history_is_scoped_and_rescans_without_a_read_event(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{
            ChannelPane, ConversationView, Engine, MAX_SHARED_CACHE_LIMIT, MessageFilter,
            PendingRemoteHistory, RemoteHistoryStatus, SharedChannelHistoryProgress, SharedScope,
        };
        use crate::app_state::{AppState, Mode, Selection};
        use gpui_kit::{AppContext as _, WindowOptions};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use store::{ChannelReadState, MessageRecord, Store, SyncState};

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
                panic!("no remote read in UI fixture")
            }
            fn wake(&self, _: session::App) -> session::BoxFuture<'_, session::Result<()>> {
                panic!("no wake in UI fixture")
            }
            fn diagnose(
                &self,
                _: &'static [session::App],
            ) -> session::BoxFuture<'_, session::Result<session::Diagnosis>> {
                panic!("no diagnosis in UI fixture")
            }
        }

        cx.update(gpui_kit::init);
        let store = Arc::new(Store::open_in_memory().unwrap());
        crate::demo::seed(&store);
        let channel = store.channel("demo-channel-1-1").unwrap().unwrap();
        // Metadata upserts intentionally preserve unread on existing channels.
        store
            .apply_channel_read_states(&[ChannelReadState {
                channel_id: channel.id.clone(),
                unread: true,
                last_message_at: None,
                read_until: None,
            }])
            .unwrap();
        assert!(store.channel(&channel.id).unwrap().unwrap().unread);
        let normal = SyncState {
            older_cursor: Some(format!(
                "https://graph.microsoft.com/v1.0/teams/{}/channels/{}/messages?$skiptoken=first",
                channel.team_id, channel.id
            )),
            ..Default::default()
        };
        store.set_sync_state(&channel.id, &normal).unwrap();
        let session = crate::runtime::handle()
            .block_on(session::Session::with_transport(
                Arc::new(NoReads),
                session::SessionConfig {
                    native_http: true,
                    ..Default::default()
                },
            ))
            .unwrap();
        let engine = Arc::new(Engine::new(graph::Graph::new(session), store.clone()));
        let target = store.clone();
        let (handle, view) = cx.update(|cx| {
            let app = cx.new(|_| {
                let mut state = AppState::new(
                    target,
                    Mode {
                        demo: true,
                        read_only: true,
                        ..Default::default()
                    },
                );
                state.sidebar.teams = state.store.sidebar().unwrap().teams;
                state.selection = Some(Selection::Channel("demo-channel-1-1".into()));
                state
            });
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ConversationView::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.select_pane(ChannelPane::Shared, cx);
                view.run_shared(SharedCommand::Scope(SharedScope::Messages), window, cx);
                assert!(!view.shared.message_cache.remote.available);
                // Install the original work engine only after opening the safe
                // demo view. No actual token or channel request is executed.
                view.app.update(cx, |state, _| {
                    state.mode.demo = false;
                    state.engine = Some(engine.clone());
                });
                view.refresh_remote_history_availability(cx);
                assert!(view.remote_history_local_ready(cx));
                assert!(view.shared.message_cache.remote.can_start());
                let (original, context) = view.remote_history_work_context(cx).unwrap();
                let plan = original.shared_channel_history_plan(&context.conversation).unwrap().unwrap();

                // The worker is represented by a completed synthetic result.
                // A stale or duplicate UI action must not dispatch another read.
                let flag = Arc::new(AtomicBool::new(false));
                let (_, abort) = crate::runtime::spawn_abortable(async {});
                let remote = &mut view.shared.message_cache.remote;
                remote.context = Some(context.clone());
                remote.available = false;
                remote.pending = Some(PendingRemoteHistory { flag: flag.clone(), abort: Some(abort) });
                let generation = view.shared.message_generation;
                view.run_shared(SharedCommand::LoadRemoteHistory(generation), window, cx);
                assert!(view.shared.message_cache.remote.owns(&flag));
                view.shared.set_filter(MessageFilter::Files);
                view.shared.set_query("Remote-only".into());
                assert_eq!(view.shared.message_page().matched, 0);
                // Core's independently tested insert-only transaction produces
                // this same local cache result. Complete the real UI callback.
                let record = MessageRecord {
                    conversation_id: context.conversation.clone(), message_id: "synthetic-remote-history".into(),
                    reply_to_id: None, sender_id: None, sender_name: Some("Synthetic".into()),
                    created_at: chrono::Utc::now(), edited_at: None, deleted: false, body_html: "<p>Message</p>".into(),
                    attachments_json: r#"[{"content_type":"reference","name":"Remote-only.docx","url":"https://demo.invalid/Remote-only.docx","text":null,"size":10}]"#.into(),
                    reactions_json: "[]".into(), mentions_json: "[]".into(), links_json: "[]".into(),
                    subject: None, sender_application_id: None, call_event_json: None, importance: Default::default(),
                };
                store.upsert_messages(&[record]).unwrap();
                store.apply_channel_read_states(&[ChannelReadState {
                    channel_id: channel.id.clone(),
                    unread: true,
                    last_message_at: None,
                    read_until: None,
                }]).unwrap();
                assert!(store.channel(&channel.id).unwrap().unwrap().unread);
                // Run the real callback writable so the ordinary read-receipt
                // path would not be suppressed by read-only mode.
                view.app.update(cx, |state, _| state.mode.read_only = false);
                view.finish_remote_history(context.clone(), flag.clone(), Some((plan, Ok(SharedChannelHistoryProgress {
                    inserted: 1, pages_read: 1, can_continue: true, replies_partial: true, limit_reached: false,
                }))), cx);
                view.app.update(cx, |state, _| state.mode.read_only = true);
                assert!(matches!(view.shared.message_cache.remote.status, Some(RemoteHistoryStatus::Progress(_))));
                assert_eq!(view.shared.query, "Remote-only");
                assert_eq!(view.shared.message_page().matched, 1);
                assert_eq!(store.sync_state(&channel.id).unwrap(), Some(normal.clone()));
                assert!(store.channel(&channel.id).unwrap().unwrap().unread);
                let scanned = view.shared.message_cache.scanned;
                view.shared.message_cache.scanned = MAX_SHARED_CACHE_LIMIT;
                assert!(!view.remote_history_local_ready(cx));
                view.shared.message_cache.scanned = scanned;

                // Org departure is synchronous even without a Status event:
                // the worker's flag is registered before its first request.
                let old_plan = view.shared.message_cache.remote.plan.take().unwrap();
                let old = view.register_remote_history_cancellation(&context, cx).unwrap();
                let (_, abort) = crate::runtime::spawn_abortable(std::future::pending::<()>());
                view.shared.message_cache.remote.pending = Some(PendingRemoteHistory { flag: old.clone(), abort: Some(abort) });
                let app = view.app.clone();
                app.update(cx, |state, cx| state.set_shown(false, cx));
                assert!(old.load(Ordering::Acquire));
                view.cancel_bulk_delete_if_session_changed(cx);
                app.update(cx, |state, cx| {
                    // Re-entry reloads settings and saves the real org list
                    // outside demo mode. Keep this fixture wholly synthetic.
                    let original = state.engine.take();
                    state.mode.demo = true;
                    state.set_shown(true, cx);
                    state.mode.demo = false;
                    state.engine = original;
                });
                view.refresh_shared_after_visibility_change(cx);
                view.finish_remote_history(context, old, Some((old_plan, Err(super::SharedChannelHistoryError::Stale))), cx);
                assert!(view.shared.message_cache.remote.status.is_none());

                // Covering the view also cancels ownership immediately.
                let (engine, context) = view.remote_history_work_context(cx).unwrap();
                let plan = engine.shared_channel_history_plan(&context.conversation).unwrap().unwrap();
                let flag = view.register_remote_history_cancellation(&context, cx).unwrap();
                let (_, abort) = crate::runtime::spawn_abortable(std::future::pending::<()>());
                view.shared.message_cache.remote.context = Some(context.clone());
                view.shared.message_cache.remote.pending = Some(PendingRemoteHistory { flag: flag.clone(), abort: Some(abort) });
                view.set_covered(true, cx);
                assert!(flag.load(Ordering::Acquire));
                assert!(!view.shared.message_cache.remote.owns(&flag));
                view.finish_remote_history(context, flag, Some((plan, Err(super::SharedChannelHistoryError::Stale))), cx);
                assert!(view.shared.message_cache.remote.status.is_none());
                view.app.update(cx, |state, _| {
                    state.mode.demo = true;
                    state.engine = None;
                });
            });
        }).unwrap();
    }

    #[gpui_kit::test]
    fn access_overview_demo_read_only_closes_and_clears_on_org_switch(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{AccessPanelState, ChannelPane, ConversationView};
        use crate::app_state::{AppState, Mode, Selection};
        use gpui_kit::{AppContext as _, WindowOptions};
        use std::sync::Arc;
        use store::Store;
        cx.update(gpui_kit::init);
        let store = Arc::new(Store::open_in_memory().unwrap());
        crate::demo::seed(&store);
        let (handle, view) = cx.update(|cx| {
            let app = cx.new(|_| {
                let mut state = AppState::new(
                    store,
                    Mode {
                        demo: true,
                        read_only: true,
                        ..Default::default()
                    },
                );
                state.sidebar.teams = state.store.sidebar().unwrap().teams;
                state.selection = Some(Selection::Channel("demo-channel-1-1".into()));
                state
            });
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ConversationView::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.select_pane(ChannelPane::Shared, cx);
                let Listing::Ready(entries) = &view.shared.listing else {
                    panic!("demo listing not ready")
                };
                let index = entries.iter().position(|e| !e.is_folder()).unwrap();
                let folder_index = entries.iter().position(DriveEntry::is_folder).unwrap();
                let parent = view.shared.path.as_ref().unwrap().current().clone();
                let generation = view.shared.generation;
                view.run_shared(SharedCommand::AccessOverview(index, generation), window, cx);
                let panel = view.shared.access_overview.as_ref().unwrap();
                let AccessPanelState::Ready(overview) = &panel.state else {
                    panic!("demo overview not ready")
                };
                assert_eq!(overview.permissions.len(), 4);
                assert_eq!(
                    overview.permissions[0].principals[0]
                        .display_name
                        .as_deref(),
                    Some("Alex Demo")
                );
                assert!(view.access_panel_current(panel, cx));
                // In a writable view the read-only overview still blocks
                // new drops, without cancelling existing upload work.
                view.app.update(cx, |state, _| state.mode.read_only = false);
                view.shared.uploads_running = 1;
                view.upload_paths(vec![std::path::PathBuf::from("synthetic-blocked-drop")], cx);
                assert_eq!(view.shared.uploads_running, 1);
                assert!(view.access_overview_active(cx));
                assert_eq!(
                    view.app
                        .read(cx)
                        .notice
                        .as_ref()
                        .map(|notice| notice.text.as_str()),
                    Some(crate::i18n::tr("shared_tab.access_upload_blocked").as_str()),
                );
                view.shared.uploads_running = 0;
                view.app.update(cx, |state, _| state.mode.read_only = true);
                // A stale row command behind the visible panel is ignored.
                view.run_shared(SharedCommand::Open(folder_index, generation), window, cx);
                assert_eq!(view.shared.path.as_ref().unwrap().current(), &parent);
                assert!(view.shared.access_overview.is_some());
                // Simulate cancellation/epoch invalidation without a separate
                // AppState notification. A new visible row command must work.
                let previous = view
                    .shared
                    .access_overview
                    .as_ref()
                    .unwrap()
                    .cancelled
                    .clone();
                previous.store(true, Ordering::Release);
                assert!(!view.access_overview_active(cx));
                // Once the stored panel is stale, it no longer hides
                // the library or prevents a new file drop.
                view.app.update(cx, |state, _| state.mode.read_only = false);
                let missing = tempfile::tempdir().unwrap().path().join("not-present");
                view.upload_paths(vec![missing], cx);
                assert_eq!(view.shared.uploads_running, 1);
                view.app.update(cx, |state, _| state.mode.read_only = true);
                view.run_shared(SharedCommand::AccessOverview(index, generation), window, cx);
                let current = view.shared.access_overview.as_ref().unwrap();
                assert!(!Arc::ptr_eq(&previous, &current.cancelled));
                assert!(view.access_panel_current(current, cx));
                view.run_shared(SharedCommand::CloseAccessOverview, window, cx);
                assert!(view.shared.access_overview.is_none());
                view.run_shared(SharedCommand::AccessOverview(index, generation), window, cx);
                let flag = view
                    .shared
                    .access_overview
                    .as_ref()
                    .unwrap()
                    .cancelled
                    .clone();
                let app = view.app.clone();
                app.update(cx, |state, cx| state.set_shown(false, cx));
                assert!(flag.load(Ordering::Acquire));
                view.cancel_bulk_delete_if_session_changed(cx);
                assert!(view.shared.access_overview.is_none());
                app.update(cx, |state, cx| state.set_shown(true, cx));
                assert!(view.shared.access_overview.is_none());
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn folder_archive_context_rejects_refresh_cover_and_org_reentry(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{ChannelPane, ConversationView, FolderArchiveContext, PendingFolderArchive};
        use crate::app_state::{AppState, Mode, Selection};
        use gpui_kit::{AppContext as _, WindowOptions};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use store::Store;
        cx.update(gpui_kit::init);
        let store = Arc::new(Store::open_in_memory().unwrap());
        crate::demo::seed(&store);
        let (handle, view) = cx.update(|cx| {
            let app = cx.new(|_| {
                let mut state = AppState::new(
                    store,
                    Mode {
                        demo: true,
                        ..Default::default()
                    },
                );
                state.sidebar.teams = state.store.sidebar().unwrap().teams;
                state.selection = Some(Selection::Channel("demo-channel-1-1".into()));
                state
            });
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ConversationView::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |_, _, cx| {
            view.update(cx, |view, cx| {
                view.select_pane(ChannelPane::Shared, cx);
                let capture = |view: &ConversationView, cx: &gpui_kit::App| {
                    let Listing::Ready(entries) = &view.shared.listing else {
                        panic!("demo listing not ready")
                    };
                    let (index, entry) = entries
                        .iter()
                        .enumerate()
                        .find(|(_, e)| e.is_folder())
                        .unwrap();
                    FolderArchiveContext {
                        conversation: view.conversation_id().unwrap(),
                        folder: view.shared.path.as_ref().unwrap().current().clone(),
                        entry: entry.clone(),
                        index,
                        generation: view.shared.generation,
                        org_epoch: view.app.read(cx).org_visibility_epoch(),
                        demo: true,
                        engine: None,
                    }
                };
                let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
                let original = capture(view, cx);
                assert!(view.folder_archive_context_matches(&original, cx));
                let flag = Arc::new(AtomicBool::new(false));
                view.shared.pending_folder_archive = Some(PendingFolderArchive {
                    flag: flag.clone(),
                    permit: Some(semaphore.clone().try_acquire_owned().unwrap()),
                    preparation: None,
                });
                view.load_library(cx);
                assert!(!view.folder_archive_context_matches(&original, cx));
                assert!(flag.load(Ordering::Acquire));
                let pre_cover = capture(view, cx);
                let flag = Arc::new(AtomicBool::new(false));
                view.shared.pending_folder_archive = Some(PendingFolderArchive {
                    flag: flag.clone(),
                    permit: Some(semaphore.clone().try_acquire_owned().unwrap()),
                    preparation: None,
                });
                view.set_covered(true, cx);
                assert!(!view.folder_archive_context_matches(&pre_cover, cx));
                assert!(flag.load(Ordering::Acquire));
                assert!(semaphore.clone().try_acquire_owned().is_ok());
                view.set_covered(false, cx);
                let pre_switch = capture(view, cx);
                let cancel = Arc::new(AtomicBool::new(false));
                let app = view.app.clone();
                assert!(app.update(cx, |state, _| {
                    state.register_org_leave_cancellation(pre_switch.org_epoch, &cancel)
                }));
                app.update(cx, |state, cx| state.set_shown(false, cx));
                assert!(cancel.load(Ordering::Acquire));
                app.update(cx, |state, cx| state.set_shown(true, cx));
                assert!(!view.folder_archive_context_matches(&pre_switch, cx));
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn shared_filter_escape_preserves_an_unrelated_folder_edit(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, EntityInputHandler as _, WindowOptions};
        use std::sync::Arc;
        use store::Store;

        use super::{ChannelPane, ConversationView};
        use crate::app_state::{AppState, Mode, Selection};

        cx.update(gpui_kit::init);
        let store = Arc::new(Store::open_in_memory().unwrap());
        crate::demo::seed(&store);
        let (handle, view) = cx.update(|cx| {
            let app = cx.new(|_| {
                let mut state = AppState::new(
                    store,
                    Mode {
                        demo: true,
                        ..Default::default()
                    },
                );
                state.sidebar.teams = state.store.sidebar().unwrap().teams;
                state.selection = Some(Selection::Channel("demo-channel-1-1".into()));
                state
            });
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ConversationView::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.select_pane(ChannelPane::Shared, cx);
                assert!(view.shared_active());
                view.toggle_shared_search(window, cx);
                let search = view.shared.search.as_ref().unwrap().0.clone();
                search.update(cx, |input, cx| input.set_value("Roadmap", window, cx));
                view.shared.set_query("Roadmap".into());
                view.toggle_new_folder(window, cx);
                assert!(view.shared.new_folder_open);
                view.new_folder_input
                    .as_ref()
                    .unwrap()
                    .update(cx, |input, cx| {
                        input.set_value("Unsubmitted draft", window, cx);
                    });
                search.update(cx, |input, cx| input.focus(window, cx));
            });
            window.render_frame(cx);
            let input = view.read(cx).shared.search.as_ref().unwrap().0.clone();
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "ka", None, window, cx);
            });
            assert!(view.read(cx).shared_search_has_focus(window, cx));
            assert!(input.update(cx, |input, cx| {
                input.marked_text_range(window, cx).is_some()
            }));
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(view.read(cx).shared.new_folder_open);
            assert!(view.read(cx).shared.search.is_some());
            input.update(cx, |input, cx| input.unmark_text(window, cx));
            window.press("escape", cx);
            window.render_frame(cx);
            let view = view.read(cx);
            assert!(view.shared.search.is_none());
            assert!(view.shared.query.is_empty());
            assert!(view.shared.new_folder_open);
            assert_eq!(
                view.new_folder_input
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .value()
                    .as_ref(),
                "Unsubmitted draft"
            );
            assert!(view.focus_handle.is_focused(window));
        })
        .unwrap();
    }

    #[test]
    fn library_mutation_rejects_old_menus_and_clears_confirmation_on_navigation() {
        let mut state = library();
        let entry = match &state.listing {
            Listing::Ready(entries) => entries[0].clone(),
            _ => unreachable!(),
        };
        state.path = Some(super::LibraryPath::new(super::Crumb {
            name: "General".into(),
            folder: super::DriveFolder {
                drive_id: entry.drive_id.clone(),
                item_id: entry.parent_item_id.clone().unwrap(),
            },
            web_url: "https://demo.sharepoint.example".into(),
        }));
        assert_eq!(state.mutable_entry(0, 0), Some(entry.clone()));
        state.generation += 1;
        assert!(state.mutable_entry(0, 0).is_none());
        state.rename_entry = Some(entry);
        state.new_folder_open = true;
        state.clear_edit();
        assert!(state.rename_entry.is_none());
        assert!(!state.new_folder_open);
        state.mutation_running = Some(state.generation);
        assert!(state.mutable_entry(0, state.generation).is_none());
        state.mutation_running = None;
        state.uploads_running = 1;
        assert!(state.mutable_entry(0, state.generation).is_none());
        state.uploads_running = 0;
        state.creations_running = 1;
        assert!(state.mutable_entry(0, state.generation).is_none());
    }

    #[test]
    fn a_renamed_file_keeps_its_extension() {
        let mut demo = DemoLibrary::default();
        let root = demo.root("channel", "General");
        let mut entry = demo
            .children(&root.id)
            .into_iter()
            .find(|entry| !entry.is_folder())
            .unwrap();
        for (name, stem, extension) in [
            ("Plan.v2.docx", "Plan.v2", ".docx"),
            ("README", "README", ""),
            (".gitignore", ".gitignore", ""),
        ] {
            entry.name = name.into();
            assert_eq!(super::split_extension(&entry), (stem, extension));
        }
        entry.name = "Release 1.2".into();
        entry.child_count = Some(0);
        assert_eq!(super::split_extension(&entry), ("Release 1.2", ""));
    }

    #[test]
    fn library_mutation_reports_interrupted_write_as_unconfirmed() {
        let interrupted = teams_core::Error::Graph(graph::Error::Session(
            session::Error::WriteInterrupted("lost connection".into()),
        ));
        assert_eq!(
            super::library_mutation_error_key(&interrupted),
            "shared_tab.change_unconfirmed"
        );
        for (status, key) in [
            (0, "shared_tab.change_unconfirmed"),
            (408, "shared_tab.change_unconfirmed"),
            (503, "shared_tab.change_unconfirmed"),
            (403, "shared_tab.permission_denied"),
            (412, "shared_tab.item_changed"),
            (409, "shared_tab.name_conflict"),
        ] {
            let error = teams_core::Error::Graph(graph::Error::Session(session::Error::api(
                status,
                "https://graph.microsoft.com/mock",
                serde_json::json!({}),
            )));
            assert_eq!(super::library_mutation_error_key(&error), key);
        }
        let changed = teams_core::Error::Graph(graph::Error::LibraryItemChanged);
        assert_eq!(
            super::library_mutation_error_key(&changed),
            "shared_tab.item_changed"
        );
    }

    #[test]
    fn mutation_completion_refreshes_unresolved_root_and_respects_operation_owner() {
        let mut state = library();
        let parent = super::DriveFolder {
            drive_id: "drive".into(),
            item_id: "root".into(),
        };
        state.listing = Listing::Loading;
        state.mutation_running = Some(2);
        assert!(!state.finish_mutation(1, &parent, None));
        assert_eq!(state.mutation_running, Some(2));
        assert!(state.finish_mutation(2, &parent, None));
        assert!(state.mutation_running.is_none());
        assert!(!state.finish_mutation(2, &parent, None));
    }

    #[test]
    fn library_mutation_completion_preserves_a_messages_filter() {
        let mut demo = DemoLibrary::default();
        let root = demo.root("channel", "General");
        let folder = demo
            .children(&root.id)
            .into_iter()
            .find(DriveEntry::is_folder)
            .unwrap();
        for (scope, expected_query) in [
            (super::SharedScope::Library, ""),
            (super::SharedScope::Messages, "Roadmap"),
        ] {
            let mut state = library();
            let mut path = super::LibraryPath::new(super::Crumb {
                name: root.name.clone(),
                folder: root.folder(),
                web_url: root.web_url.clone(),
            });
            path.enter(&folder);
            state.path = Some(path);
            state.scope = scope;
            state.set_query("Roadmap".into());
            state.mutation_running = Some(2);
            assert!(state.finish_mutation(2, &root.folder(), Some(&folder.folder())));
            assert_eq!(state.path.as_ref().unwrap().current(), &root.folder());
            assert_eq!(state.query, expected_query);
            assert!(state.mutation_running.is_none());
        }
    }

    #[test]
    fn library_change_exits_a_changed_subtree_without_affecting_unrelated_folders() {
        let mut demo = DemoLibrary::default();
        let root = demo.root("channel", "General");
        let folder = demo
            .children(&root.id)
            .into_iter()
            .find(DriveEntry::is_folder)
            .unwrap();
        let nested = demo.create_folder(&folder.id, "Nested");
        let mut state = library();
        let mut path = super::LibraryPath::new(super::Crumb {
            name: root.name.clone(),
            folder: root.folder(),
            web_url: root.web_url.clone(),
        });
        path.enter(&folder);
        path.enter(&nested);
        state.path = Some(path);
        assert!(state.return_from_changed_folder(&folder.folder()));
        assert_eq!(state.path.as_ref().unwrap().current(), &root.folder());
        assert!(!state.return_from_changed_folder(&folder.folder()));
    }

    #[test]
    fn bulk_selection_requires_exact_current_file_identities_and_generation() {
        let mut demo = DemoLibrary::default();
        let root = demo.root("channel", "General");
        let mut state = library();
        state.path = Some(super::LibraryPath::new(super::Crumb {
            name: root.name.clone(),
            folder: root.folder(),
            web_url: root.web_url.clone(),
        }));
        state.select_all_files(true);
        let generation = state.generation;
        let selected = state.selected_files(generation).unwrap();
        assert!(selected.len() > 1);
        assert!(
            selected.iter().all(|entry| !entry.is_folder()
                && entry.parent_item_id.as_deref() == Some(root.id.as_str()))
        );
        state.set_sort(super::LibrarySort {
            descending: true,
            ..Default::default()
        });
        assert!(state.selected_files(generation).is_none());
        let reordered = state.selected_files(state.generation).unwrap();
        let ids = |files: &[DriveEntry]| {
            files
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(ids(&selected), ids(&reordered));
        state.set_query("not-in-demo".into());
        assert!(state.selected_files(state.generation).is_none());
    }

    #[test]
    fn bulk_selection_refuses_folder_and_cross_drive_or_duplicate_identity() {
        let mut demo = DemoLibrary::default();
        let root = demo.root("channel", "General");
        let mut state = library();
        state.path = Some(super::LibraryPath::new(super::Crumb {
            name: root.name.clone(),
            folder: root.folder(),
            web_url: root.web_url.clone(),
        }));
        let Listing::Ready(entries) = &mut state.listing else {
            unreachable!()
        };
        let folder = entries.iter().position(DriveEntry::is_folder).unwrap();
        state.selected.insert(folder);
        assert!(state.selected_files(state.generation).is_none());
        state.selected.clear();
        let Listing::Ready(entries) = &mut state.listing else {
            unreachable!()
        };
        let first = entries.iter().position(|entry| !entry.is_folder()).unwrap();
        entries[first].drive_id = "different-drive".into();
        state.selected.insert(first);
        assert!(state.selected_files(state.generation).is_none());
        let Listing::Ready(entries) = &mut state.listing else {
            unreachable!()
        };
        entries[first].drive_id = root.drive_id.clone();
        let duplicate = entries[first].clone();
        entries.push(duplicate);
        state.selected.insert(entries.len() - 1);
        assert!(state.selected_files(state.generation).is_none());
    }

    #[test]
    fn library_read_actions_cannot_target_a_new_listing_using_a_stale_row_index() {
        let mut state = library();
        let initial_generation = state.generation;
        assert!(state.listed_entry(0, initial_generation).is_some());
        state.generation += 1; // start refresh
        state.listing = Listing::Loading;
        assert!(state.listed_entry(0, initial_generation).is_none());
        state.listing = library().listing;
        assert!(state.listed_entry(0, initial_generation).is_none());
        assert!(state.listed_entry(0, state.generation).is_some());
        state.set_query("not-in-demo".into());
        assert!(state.listed_entry(0, state.generation).is_none());
    }

    #[test]
    fn library_filter_select_all_uses_only_visible_original_indices() {
        let mut state = library();
        let name = match &state.listing {
            Listing::Ready(entries) => entries
                .iter()
                .find(|entry| !entry.is_folder())
                .unwrap()
                .name
                .clone(),
            _ => unreachable!(),
        };
        state.select_all_files(true);
        assert!(state.selected.len() > 1);
        state.set_query(name.clone());
        assert!(state.selected.is_empty());
        state.select_all_files(true);
        assert_eq!(
            state.selected,
            state
                .visible_indices()
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
        );
        assert_eq!(state.selected.len(), 1);
        let selected = state.selected.clone();
        let links = state.selected_links();
        state.set_sort(super::LibrarySort {
            descending: true,
            ..Default::default()
        });
        assert_eq!(state.selected, selected);
        assert_eq!(state.selected_links(), links);
        state.close_search();
        assert!(state.selected.is_empty());
    }

    #[test]
    fn select_all_skips_folders_and_clears_the_selection() {
        let mut state = library();
        let Listing::Ready(entries) = &state.listing else {
            unreachable!()
        };
        let folder = entries.iter().position(DriveEntry::is_folder).unwrap();
        let files = entries.iter().filter(|entry| !entry.is_folder()).count();
        state.select_file(folder, true);
        state.select_file(usize::MAX, true);
        assert!(state.selected.is_empty());
        state.select_all_files(true);
        assert_eq!(state.selected.len(), files);
        assert!(!state.selected.contains(&folder));
        state.select_all_files(false);
        assert_eq!(state.selected_links(), None);
    }

    #[test]
    fn links_follow_display_order_and_exclude_unchecked_files() {
        let mut state = library();
        let Listing::Ready(entries) = &state.listing else {
            unreachable!()
        };
        let mut files = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| !entry.is_folder());
        let (first, a) = files.next().unwrap();
        let (second, b) = files.next().unwrap();
        let expected = format!("{}\n{}", a.web_url, b.web_url);
        let remaining = b.web_url.clone();
        state.select_file(second, true);
        state.select_file(first, true);
        assert_eq!(state.selected_links(), Some(expected));
        state.select_file(first, false);
        assert_eq!(state.selected_links(), Some(remaining));
    }

    #[test]
    fn a_threads_channel_calls_its_first_tab_conversation() {
        assert_eq!(super::posts_label_of(ChannelKind::Posts), "Posts");
        assert_eq!(super::posts_label_of(ChannelKind::Threads), "Conversation");
    }
}
