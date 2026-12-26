use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::*;
use state::download_actions::{folder_archive_error_message, try_folder_archive_permit};
use state::folder_archive::{FolderArchiveError, PreparedFolderArchive};
use store::{ChannelTabRecord, Store};
use teams_core::{
    AccessLink, AccessLinkScope, AccessLinkType, AccessOrigin, AccessOverviewError,
    AccessPermission, AccessPrincipal, AccessPrincipalKind, AccessRole, DriveEntry, DriveFolder,
    LibraryAccessOverview,
};

use super::ConversationView;
use crate::active_locale::localized_input;
use crate::app_state::{AppState, Selection};
use crate::backend::Engine;
use crate::channel_files::{
    Crumb, DirectLibraryFolder, DownloadSource, LibraryPath, LibrarySort, MessageFilter,
    SharedContent, SharedItem, file_card, library_file, library_name_matches, shared_items,
    sorted_entries, visible_library_indices,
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
const ITEM_SCAN_LIMIT: usize = 5000;

struct BulkDeleteCancellation {
    flag: Arc<AtomicBool>,
    engine: Weak<Engine>,
    original: Option<LibraryWriteContext>,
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
    original: LibraryWriteContext,
    conversation: String,
    folder: DriveFolder,
    generation: u64,
    org_epoch: usize,
    files: Vec<DriveEntry>,
    demo: bool,
    engine: Option<Weak<Engine>>,
}

/// Non-owning origin for navigation metadata. Matching IDs alone never
/// reauthorize a previous path on another engine, account or organization.
#[derive(Clone)]
struct LibraryOrigin {
    identity: Arc<()>,
    engine: Weak<Engine>,
    store: Weak<Store>,
    session: teams_core::SessionEpochGuard,
    account: Option<String>,
    channel: String,
    team: String,
    org_epoch: usize,
}

impl LibraryOrigin {
    fn eligible(state: &AppState, channel: &str) -> bool {
        state.shown
            && !state.mode.demo
            && !state.mode.read_only
            && state.mode.context == state::account_context::TeamsContext::Work
            && matches!(&state.selection, Some(Selection::Channel(current)) if current == channel)
    }

    fn capture(state: &AppState, channel: &str) -> Option<Self> {
        if !Self::eligible(state, channel) {
            return None;
        }
        let engine = state.engine.as_ref()?;
        if !Arc::ptr_eq(engine.store(), &state.store) {
            return None;
        }
        let session = engine.remote().session();
        if !session.is_native() {
            return None;
        }
        let guard = session.epoch_guard(session.cache_key())?;
        let team = state.store.channel(channel).ok()??.team_id;
        if team.is_empty() {
            return None;
        }
        Some(Self {
            identity: Arc::new(()),
            engine: Arc::downgrade(engine),
            store: Arc::downgrade(&state.store),
            session: guard,
            account: state.account.name().map(str::to_owned),
            channel: channel.into(),
            team,
            org_epoch: state.org_visibility_epoch(),
        })
    }

    fn matches(&self, state: &AppState) -> bool {
        if !Self::eligible(state, &self.channel)
            || state.org_visibility_epoch() != self.org_epoch
            || state.account.name() != self.account.as_deref()
            || !self.session.is_current()
            || !self
                .store
                .upgrade()
                .is_some_and(|store| Arc::ptr_eq(&store, &state.store))
        {
            return false;
        }
        let Some(engine) = state.engine.as_ref() else {
            return false;
        };
        if !self
            .engine
            .upgrade()
            .is_some_and(|previous| Arc::ptr_eq(&previous, engine))
            || !Arc::ptr_eq(engine.store(), &state.store)
        {
            return false;
        }
        let session = engine.remote().session();
        session.is_native()
            && !session.is_revoked()
            && session.cache_key() == self.session.expected_key()
            && state
                .store
                .channel(&self.channel)
                .ok()
                .flatten()
                .is_some_and(|channel| channel.team_id == self.team)
    }
}

/// Immutable navigation input for a future explicit folder import. It is
/// neither consent nor a service receipt. The original origin is non-owning,
/// and the exact observed chain/root URL is kept only in the operation.
#[allow(dead_code)]
struct FolderUploadInput {
    origin: LibraryOrigin,
    generation: u64,
    chain: Vec<DirectLibraryFolder>,
    original_root_web_url: String,
    strict_chain: Vec<session::OriginalFolderIdentity>,
}

/// Freeze ordinary write consent/picker against the exact original view,
/// account, store, engine, session epoch and visible library generation.
#[derive(Clone)]
struct LibraryWriteContext {
    folder: DriveFolder,
    generation: u64,
    channel: String,
    org_epoch: usize,
    demo: bool,
    account: Option<String>,
    store: Weak<Store>,
    engine: Option<Weak<Engine>>,
    session: Option<teams_core::SessionEpochGuard>,
}

impl LibraryWriteContext {
    /// Compare only the owning account/session, independent of pane and
    /// listing navigation. A submitted batch may settle after the user
    /// visits another pane, but its result must never reach another account
    /// or a new epoch of the same engine.
    fn session_owner_current(&self, state: &AppState) -> bool {
        if self.demo != state.mode.demo
            || self.account.as_deref() != state.account.name()
            || !self
                .store
                .upgrade()
                .is_some_and(|store| Arc::ptr_eq(&store, &state.store))
        {
            return false;
        }
        match (&self.engine, &state.engine, &self.session) {
            (None, None, None) => self.demo,
            (Some(previous), Some(current), Some(guard)) if !self.demo => {
                let session = current.remote().session();
                previous
                    .upgrade()
                    .is_some_and(|engine| Arc::ptr_eq(&engine, current))
                    && Arc::ptr_eq(current.store(), &state.store)
                    && guard.is_current()
                    && guard.expected_key() == session.cache_key()
                    && !session.is_revoked()
            }
            (Some(previous), Some(current), None) if self.demo => previous
                .upgrade()
                .is_some_and(|engine| Arc::ptr_eq(&engine, current)),
            _ => false,
        }
    }
}

struct PendingLibraryOrigin {
    origin: LibraryOrigin,
    generation: u64,
    folder: Option<DriveFolder>,
}

struct LibraryListingOrigin {
    identity: Arc<()>,
    generation: u64,
    folder: DriveFolder,
}

pub(super) struct SharedState {
    scope: SharedScope,
    filter: MessageFilter,
    query: String,
    sort: LibrarySort,
    search: Option<(Entity<InputState>, Subscription)>,
    path: Option<LibraryPath>,
    original_library_origin: Option<LibraryOrigin>,
    pending_library_origin: Option<PendingLibraryOrigin>,
    listing_library_origin: Option<LibraryListingOrigin>,
    listing: Listing,
    selected: BTreeSet<usize>,
    generation: u64,
    new_folder_open: bool,
    rename_entry: Option<DriveEntry>,
    ordinary_editor_workflow: Option<Vec<session::OrdinaryFileLease>>,
    ordinary_editor_context: Option<LibraryWriteContext>,
    mutation_running: Option<u64>,
    bulk_delete_cancel: Option<BulkDeleteCancellation>,
    pending_folder_archive: Option<PendingFolderArchive>,
    access_overview: Option<AccessPanel>,
    bulk_delete_progress: Option<(usize, usize)>,
    uploads_running: usize,
    creations_running: usize,
    pub(super) items: Vec<SharedItem>,
    message_generation: u64,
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
            original_library_origin: None,
            pending_library_origin: None,
            listing_library_origin: None,
            listing: Listing::Loading,
            selected: BTreeSet::new(),
            generation: 0,
            new_folder_open: false,
            rename_entry: None,
            ordinary_editor_workflow: None,
            ordinary_editor_context: None,
            mutation_running: None,
            bulk_delete_cancel: None,
            pending_folder_archive: None,
            access_overview: None,
            bulk_delete_progress: None,
            uploads_running: 0,
            creations_running: 0,
            items: Vec::new(),
            message_generation: 0,
            listed_at: None,
        }
    }
}

impl SharedState {
    fn invalidate_library_generation(&mut self) {
        self.pending_folder_archive = None;
        self.access_overview = None;
        let previous = self.generation;
        self.generation += 1;
        // A purely local presentation change keeps the same listed entries.
        // New loads clear the listing observation before dispatch.
        if matches!(&self.listing, Listing::Ready(_))
            && let Some(origin) = self.listing_library_origin.as_mut()
            && origin.generation == previous
        {
            origin.generation = self.generation;
        }
    }

    fn clear_original_library_origin(&mut self) {
        self.original_library_origin = None;
        self.pending_library_origin = None;
        self.listing_library_origin = None;
        if let Some(path) = self.path.as_mut() {
            path.clear_original_direct_chain();
        }
    }

    fn finish_original_library_load(
        &mut self,
        generation: u64,
        root: Option<DriveEntry>,
        proof: Option<PendingLibraryOrigin>,
    ) {
        self.listing_library_origin = None;
        let proof = proof.filter(|proof| {
            proof.generation == generation
                && proof.folder.as_ref() == self.path.as_ref().map(|path| path.current())
        });
        if let Some(root) = root {
            // The original filesFolder observation can only establish a new
            // prefix for the matching fresh load, never cached or demo crumbs.
            self.clear_original_library_origin();
            if let Some(proof) = proof.filter(|proof| proof.folder.is_none()) {
                let path = LibraryPath::from_channel_root(&root);
                if path.original_direct_chain().is_some() {
                    self.original_library_origin = Some(proof.origin);
                }
                self.path = Some(path);
            } else {
                self.path = Some(LibraryPath::new(Crumb {
                    name: root.name.clone(),
                    folder: root.folder(),
                    web_url: root.web_url,
                }));
            }
        } else if proof.is_none_or(|proof| {
            proof.folder.is_none()
                || !self
                    .original_library_origin
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(&current.identity, &proof.origin.identity))
        }) {
            self.clear_original_library_origin();
        }
        if let Some((origin, path)) = self
            .original_library_origin
            .as_ref()
            .zip(self.path.as_ref())
        {
            self.listing_library_origin = Some(LibraryListingOrigin {
                identity: origin.identity.clone(),
                generation,
                folder: path.current().clone(),
            });
        }
    }

    fn original_listing_matches(&self) -> bool {
        let Some(((origin, listed), path)) = self
            .original_library_origin
            .as_ref()
            .zip(self.listing_library_origin.as_ref())
            .zip(self.path.as_ref())
        else {
            return false;
        };
        matches!(&self.listing, Listing::Ready(_))
            && Arc::ptr_eq(&origin.identity, &listed.identity)
            && listed.generation == self.generation
            && &listed.folder == path.current()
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

    pub(super) fn cover_bulk_delete_context(&mut self) {
        self.cancel_bulk_delete();
        self.clear_original_library_origin();
        self.clear_edit();
        // An open confirmation may predate the cover even if no batch is
        // running yet. Invalidate its generation without stranding a load.
        if matches!(&self.listing, Listing::Ready(_)) {
            self.invalidate_library_generation();
        }
    }

    fn clear_edit(&mut self) {
        self.new_folder_open = false;
        self.rename_entry = None;
        self.ordinary_editor_workflow = None;
        self.ordinary_editor_context = None;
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
            self.clear_original_library_origin();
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
            self.message_generation += 1;
        }
    }

    fn set_filter(&mut self, filter: MessageFilter) {
        if self.filter != filter {
            self.filter = filter;
            self.message_generation += 1;
        }
    }

    fn message_item(&self, index: usize, generation: u64) -> Option<&SharedItem> {
        if self.scope != SharedScope::Messages || generation != self.message_generation {
            return None;
        }
        self.items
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
        self.shared.clear_original_library_origin();
        self.pane = pane;
        self.shared.message_generation += 1;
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
        let Some(conversation_id) = self.conversation_id() else {
            return;
        };
        let store = self.app.read(cx).store.clone();
        let records = store
            .messages(&conversation_id, None, ITEM_SCAN_LIMIT)
            .unwrap_or_default();
        self.shared.set_items(shared_items(&records));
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
            SharedScope::Messages => render_messages(
                MessagesView {
                    items: &self.shared.items,
                    generation: self.shared.message_generation,
                    filter: self.shared.filter,
                    query: &self.shared.query,
                    search: self.shared.search.as_ref().map(|(input, _)| input),
                    download_states: self.item_download_states(downloads),
                    has_library: !self.in_chat(),
                },
                &run,
            ),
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
                    self.shared.clear_original_library_origin();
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
                if !self
                    .shared
                    .original_library_origin
                    .as_ref()
                    .is_some_and(|origin| self.library_origin_current(origin, cx))
                {
                    self.shared.clear_original_library_origin();
                }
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
                    let workflow = match self.ordinary_library_workflow(cx) {
                        Ok(leases) => Arc::new(leases),
                        Err(error) => {
                            self.show_notice(&error, cx);
                            return;
                        }
                    };
                    self.close_new_folder(cx);
                    confirm_bulk_delete(cx.entity(), plan, workflow, window, cx);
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
                    if !self.original_library_listing_current(cx) {
                        self.shared.clear_original_library_origin();
                    }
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
                    let workflow = match self.ordinary_library_workflow(cx) {
                        Ok(leases) => Arc::new(leases),
                        Err(error) => {
                            self.show_notice(&error, cx);
                            return;
                        }
                    };
                    let Some(context) = self.library_write_context(cx) else {
                        return;
                    };
                    self.close_new_folder(cx);
                    confirm_delete(cx.entity(), entry, context, workflow, window, cx);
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
                if !self.shared_active() {
                    return;
                }
                let Some(item) = self.shared.message_item(index, generation) else {
                    return;
                };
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
                    // Use the existing open/jump behavior, after validating
                    // the exact visible message row, as opposed to a stale index.
                    MessageItemAction::Open => {
                        self.run_shared(SharedCommand::OpenItem(index), window, cx);
                    }
                    MessageItemAction::JumpToPost => {
                        self.run_shared(SharedCommand::JumpToPost(index), window, cx);
                    }
                }
            }
            SharedCommand::OpenItem(index) => {
                let Some(item) = self.shared.items.get(index).cloned() else {
                    return;
                };
                match item.content {
                    SharedContent::File(card) => {
                        if !self.preview_file(
                            card.clone(),
                            DownloadSource::Share,
                            &item.message_id,
                            window,
                            cx,
                        ) {
                            self.activate_file(
                                &conversation_id,
                                &item.message_id,
                                card,
                                DownloadSource::Share,
                                cx,
                            )
                        }
                    }
                    SharedContent::Link(url) => app_base::open_link::open_url(cx, &url),
                }
            }
            SharedCommand::JumpToPost(index) => {
                let Some(message_id) = self
                    .shared
                    .items
                    .get(index)
                    .map(|item| item.message_id.clone())
                else {
                    return;
                };
                // jump_to_post only leaves the Shared pane for channels; a chat would scroll behind it.
                self.select_pane(ChannelPane::Posts, cx);
                self.jump_to_message(&conversation_id, &message_id, cx);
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
        self.shared.clear_edit();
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

    fn library_origin_current(&self, origin: &LibraryOrigin, cx: &App) -> bool {
        self.shared_active()
            && !self.covered
            && self.shared.scope == SharedScope::Library
            && self.channel_id().as_deref() == Some(origin.channel.as_str())
            && origin.matches(self.app.read(cx))
    }

    fn original_library_listing_current(&self, cx: &App) -> bool {
        self.shared.original_listing_matches()
            && self
                .shared
                .original_library_origin
                .as_ref()
                .is_some_and(|origin| self.library_origin_current(origin, cx))
    }

    /// The future preflight must use this bound path, never a cached
    /// LibraryPath prefix alone. This is still only navigation input.
    #[allow(dead_code)]
    fn bound_original_library_path(
        &self,
        cx: &App,
    ) -> Option<(&LibraryOrigin, &[DirectLibraryFolder], &str)> {
        if !self.original_library_listing_current(cx) {
            return None;
        }
        let origin = self.shared.original_library_origin.as_ref()?;
        let (chain, web_url) = self.shared.path.as_ref()?.original_direct_chain()?;
        Some((origin, chain, web_url))
    }

    /// This is a conservative admission check for the current view only.
    /// A future import command must also own its picker/consent lifecycle,
    /// register pending modal competitors (including already-open pickers),
    /// and recheck this context at each handoff. No command calls this yet.
    #[allow(dead_code)]
    fn folder_upload_idle(&self, cx: &App) -> bool {
        self.shared_active()
            && !self.covered
            && self.shared.scope == SharedScope::Library
            && self.channel_id().as_deref().is_some_and(|channel| {
                let state = self.app.read(cx);
                let Some(origin) = LibraryOrigin::capture(state, channel) else {
                    return false;
                };
                state
                    .engine
                    .as_ref()
                    .and_then(|engine| engine.original_folder_preflight_guard())
                    .is_some_and(|guard| {
                        guard.is_current() && guard.expected_key() == origin.session.expected_key()
                    })
            })
            && !matches!(&self.shared.listing, Listing::Loading)
            && self.shared.pending_library_origin.is_none()
            && self.shared.mutation_running.is_none()
            && self.shared.bulk_delete_cancel.is_none()
            && self.shared.bulk_delete_progress.is_none()
            && self.shared.pending_folder_archive.is_none()
            && self.shared.access_overview.is_none()
            && self.shared.uploads_running == 0
            && self.shared.creations_running == 0
            && !self.shared.new_folder_open
            && self.shared.rename_entry.is_none()
            && self.shared.ordinary_editor_workflow.is_none()
            && self.shared.ordinary_editor_context.is_none()
            && self.shared.selected.is_empty()
    }

    #[allow(dead_code)]
    fn capture_folder_upload_input(&self, cx: &App) -> Option<FolderUploadInput> {
        if !self.folder_upload_idle(cx) || !self.library_mutation_allowed(cx) {
            return None;
        }
        let (origin, chain, web_url) = self.bound_original_library_path(cx)?;
        let strict_chain: Vec<_> = chain
            .iter()
            .map(|crumb| {
                session::OriginalFolderIdentity::new(
                    &crumb.folder().drive_id,
                    &crumb.folder().item_id,
                    crumb.parent_id(),
                    crumb.name(),
                    crumb.e_tag(),
                )
            })
            .collect::<Result<_, _>>()
            .ok()?;
        // Reject non-Graph IDs, bad origins or noncontiguous identities now;
        // the core repeats this validation and obtains fresh service proof.
        session::OriginalFolderRequest::new(&origin.team, &origin.channel, &strict_chain, web_url)
            .ok()?;
        Some(FolderUploadInput {
            origin: origin.clone(),
            generation: self.shared.generation,
            chain: chain.to_vec(),
            original_root_web_url: web_url.into(),
            strict_chain,
        })
    }

    #[allow(dead_code)]
    fn folder_upload_input_current(&self, input: &FolderUploadInput, cx: &App) -> bool {
        if !self.folder_upload_idle(cx)
            || !self.library_mutation_allowed(cx)
            || input.generation != self.shared.generation
            || !input.origin.matches(self.app.read(cx))
        {
            return false;
        }
        self.bound_original_library_path(cx)
            .is_some_and(|(origin, chain, web_url)| {
                Arc::ptr_eq(&input.origin.identity, &origin.identity)
                    && input.chain.as_slice() == chain
                    && input.original_root_web_url == web_url
            })
    }

    /// Explicit recovery must discard the display path, not rebind its old
    /// observations. A future visible action may request a new root only
    /// after the user chooses to do so and no competing operation exists.
    #[allow(dead_code)]
    fn reset_folder_upload_path(&mut self, cx: &App) -> bool {
        if !self.folder_upload_idle(cx) {
            return false;
        }
        self.shared.clear_original_library_origin();
        self.shared.path = None;
        self.shared.invalidate_library_generation();
        self.shared.listing = Listing::Loading;
        self.shared.listed_at = None;
        true
    }

    #[allow(dead_code)]
    fn reroot_for_folder_upload(&mut self, cx: &mut Context<Self>) {
        if self.reset_folder_upload_path(cx) {
            // Path is empty, so this uses the actual channel filesFolder
            // endpoint instead of the cached displayed parent.
            self.load_library(cx);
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
        self.shared.pending_library_origin = None;
        self.shared.listing_library_origin = None;
        cx.notify();
        let state = self.app.read(cx);
        let (demo, engine) = (state.mode.demo, state.engine.clone());
        let folder = self.shared.path.as_ref().map(|path| path.current().clone());
        let at_root = self
            .shared
            .path
            .as_ref()
            .is_none_or(|path| path.crumbs().len() == 1);
        let pending_origin =
            if self.shared_active() && self.shared.scope == SharedScope::Library && !self.covered {
                if folder.is_none() {
                    LibraryOrigin::capture(state, &channel_id)
                } else {
                    self.shared
                        .original_library_origin
                        .as_ref()
                        .filter(|origin| self.library_origin_current(origin, cx))
                        .cloned()
                }
            } else {
                None
            };
        if folder.is_none() || pending_origin.is_none() {
            self.shared.clear_original_library_origin();
        }
        self.shared.pending_library_origin = pending_origin.map(|origin| PendingLibraryOrigin {
            origin,
            generation,
            folder: folder.clone(),
        });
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
        let pending = self.shared.pending_library_origin.take();
        let proof = pending.filter(|pending| {
            pending.generation == generation
                && pending.folder.as_ref() == self.shared.path.as_ref().map(|path| path.current())
                && self.library_origin_current(&pending.origin, cx)
        });
        match outcome {
            Ok((root, entries)) => {
                self.shared
                    .finish_original_library_load(generation, root, proof);
                self.shared.listing = Listing::Ready(sorted_entries(entries));
                self.shared.listed_at = Some(Instant::now());
            }
            Err(reason) => {
                if proof.is_none() {
                    self.shared.clear_original_library_origin();
                }
                self.shared.listing = Listing::Failed(reason);
            }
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
        let workflow = match self.ordinary_library_workflow(cx) {
            Ok(leases) => leases,
            Err(error) => {
                self.show_notice(&error, cx);
                return;
            }
        };
        let Some(context) = self.library_write_context(cx) else {
            return;
        };
        self.shared.clear_edit();
        self.shared.ordinary_editor_workflow = Some(workflow);
        self.shared.ordinary_editor_context = Some(context);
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
        if !self
            .shared
            .ordinary_editor_context
            .as_ref()
            .is_some_and(|context| self.library_write_context_current(context, cx))
        {
            self.shared.clear_edit();
            self.show_notice(&tr("shared_tab.item_changed"), cx);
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
        let ordinary_workflow = match self.ordinary_library_workflow(cx) {
            Ok(leases) => leases,
            Err(error) => {
                self.show_notice(&error, cx);
                return;
            }
        };
        if let Some(entry) = self.shared.rename_entry.clone() {
            if !self.library_mutation_allowed(cx)
                || !matches!(&self.shared.listing, Listing::Ready(entries) if entries.contains(&entry))
            {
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
        self.shared.clear_edit();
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
        let receiver = runtime::spawn(async move {
            let _ordinary_workflow = ordinary_workflow;
            engine.create_library_folder(&target, &name).await
        });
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
            original: self.library_write_context(cx)?,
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
        if self
            .shared
            .original_library_origin
            .as_ref()
            .is_some_and(|origin| !self.library_origin_current(origin, cx))
            || self
                .shared
                .pending_library_origin
                .as_ref()
                .is_some_and(|pending| !self.library_origin_current(&pending.origin, cx))
        {
            self.shared.clear_original_library_origin();
        }
        if self
            .shared
            .access_overview
            .as_ref()
            .is_some_and(|panel| !self.access_panel_current(panel, cx))
        {
            self.shared.access_overview = None;
        }
        if self
            .shared
            .ordinary_editor_context
            .as_ref()
            .is_some_and(|context| !self.library_write_context_current(context, cx))
        {
            self.shared.clear_edit();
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
        let same_original = batch.original.as_ref().is_none_or(|original| {
            original.session_owner_current(state)
                && state.shown
                && original.org_epoch == state.org_visibility_epoch()
        });
        if !same_engine || !same_original || state.mode.read_only || state.mode.demo {
            self.shared.cancel_bulk_delete();
        }
    }

    fn bulk_delete_context_matches(&self, plan: &BulkDeletePlan, cx: &App) -> bool {
        let state = self.app.read(cx);
        self.library_write_context_identity_current(&plan.original, cx)
            && !self.covered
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
        // One outer reservation covers all selected items, not just each
        // individual Graph DELETE. A detached worker retains its own clone.
        let ordinary_workflow = match engine.begin_ordinary_file_workflow() {
            Ok(leases) => Arc::new(leases),
            Err(error) => {
                self.show_notice(&short_error(&error), cx);
                return;
            }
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
            original: Some(plan.original.clone()),
        });
        self.shared.bulk_delete_progress = Some((0, total));
        self.shared.selected.clear();
        self.shared.clear_edit();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let _ordinary_workflow = ordinary_workflow;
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
                let worker_workflow = _ordinary_workflow.clone();
                let receiver = runtime::spawn(async move {
                    let _ordinary_workflow = worker_workflow;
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
                let same_session = {
                    let state = this.app.read(cx);
                    plan.original.session_owner_current(state)
                        && state.shown
                        && plan.original.org_epoch == state.org_visibility_epoch()
                };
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
        let ordinary_workflow = match engine.begin_ordinary_file_workflow() {
            Ok(leases) => leases,
            Err(error) => {
                self.show_notice(&short_error(&error), cx);
                return;
            }
        };
        self.shared.invalidate_library_generation();
        let operation = self.shared.generation;
        self.shared.mutation_running = Some(operation);
        self.shared.clear_edit();
        cx.notify();
        let changed_folder = entry.is_folder().then(|| entry.folder());
        let target = folder.clone();
        let receiver = runtime::spawn(async move {
            let _ordinary_workflow = ordinary_workflow;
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

    /// This reserves the known Graph file workflow families before a native
    /// picker or local read is started. Demo remains entirely local.
    fn ordinary_library_workflow(
        &self,
        cx: &App,
    ) -> Result<Vec<session::OrdinaryFileLease>, String> {
        let state = self.app.read(cx);
        if state.mode.demo {
            return Ok(Vec::new());
        }
        let engine = state
            .engine
            .as_ref()
            .ok_or_else(|| tr("conversation.notice.not_connected"))?;
        engine
            .begin_ordinary_file_workflow()
            .map_err(|error| short_error(&error))
    }

    fn library_write_context(&self, cx: &App) -> Option<LibraryWriteContext> {
        let state = self.app.read(cx);
        if !self.shared_active()
            || self.covered
            || self.shared.scope != SharedScope::Library
            || !state.shown
            || state.mode.read_only
            || self.access_overview_active(cx)
            || !matches!(&self.shared.listing, Listing::Ready(_))
        {
            return None;
        }
        let session = if state.mode.demo {
            None
        } else {
            let engine = state.engine.as_ref()?;
            if !Arc::ptr_eq(engine.store(), &state.store) {
                return None;
            }
            let session = engine.remote().session();
            Some(session.epoch_guard(session.cache_key())?)
        };
        Some(LibraryWriteContext {
            folder: self.shared.path.as_ref()?.current().clone(),
            generation: self.shared.generation,
            channel: self.channel_id()?,
            org_epoch: state.org_visibility_epoch(),
            demo: state.mode.demo,
            account: state.account.name().map(str::to_owned),
            store: Arc::downgrade(&state.store),
            engine: state.engine.as_ref().map(Arc::downgrade),
            session,
        })
    }

    fn library_write_context_current(&self, original: &LibraryWriteContext, cx: &App) -> bool {
        original.generation == self.shared.generation
            && self.library_write_context_identity_current(original, cx)
    }

    /// The bulk worker advances its own generation when it is admitted.
    /// Its exact operation generation is separately checked at each dispatch.
    fn library_write_context_identity_current(
        &self,
        original: &LibraryWriteContext,
        cx: &App,
    ) -> bool {
        let Some(current) = self.library_write_context(cx) else {
            return false;
        };
        original.folder == current.folder
            && original.channel == current.channel
            && original.org_epoch == current.org_epoch
            && original.demo == current.demo
            && original.account == current.account
            && Weak::ptr_eq(&original.store, &current.store)
            && original.store.strong_count() > 0
            && match (&original.engine, &current.engine) {
                (None, None) => original.demo,
                (Some(previous), Some(now)) => {
                    Weak::ptr_eq(previous, now) && previous.strong_count() > 0
                }
                _ => false,
            }
            && match (&original.session, &current.session) {
                (None, None) => original.demo,
                (Some(previous), Some(now)) => {
                    previous.is_current()
                        && now.is_current()
                        && previous.expected_key() == now.expected_key()
                }
                _ => false,
            }
    }

    fn upload_picker_context(&self, cx: &App) -> Option<LibraryWriteContext> {
        if self.shared.mutation_running.is_some() || self.access_overview_active(cx) {
            return None;
        }
        self.library_write_context(cx)
    }

    fn upload_picker_context_current(&self, original: &LibraryWriteContext, cx: &App) -> bool {
        self.shared.mutation_running.is_none()
            && !self.access_overview_active(cx)
            && self.library_write_context_current(original, cx)
    }

    fn confirm_original_library_delete(
        &mut self,
        original: &LibraryWriteContext,
        entry: DriveEntry,
        cx: &mut Context<Self>,
    ) {
        if !self.library_write_context_current(original, cx)
            || !matches!(&self.shared.listing, Listing::Ready(entries) if entries.contains(&entry))
        {
            self.show_notice(&tr("shared_tab.item_changed"), cx);
            return;
        }
        self.change_library_item(entry, None, cx);
    }

    fn pick_upload(&mut self, cx: &mut Context<Self>) {
        let Some(original) = self.upload_picker_context(cx) else {
            return;
        };
        let workflow = match self.ordinary_library_workflow(cx) {
            Ok(leases) => leases,
            Err(error) => {
                self.show_notice(&error, cx);
                return;
            }
        };
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            // Reserve even while the OS dialog is still open. On acceptance,
            // upload_paths reserves its workers before this lease drops.
            let _ordinary_workflow = workflow;
            if let Ok(Ok(Some(paths))) = receiver.await {
                this.update(cx, |this, cx| {
                    if this.upload_picker_context_current(&original, cx) {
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
        if self.pane != ChannelPane::Shared
            || self.shared.scope != SharedScope::Library
            || self.covered
            || !self.app.read(cx).shown
            || !matches!(&self.shared.listing, Listing::Ready(_))
        {
            return;
        }
        let Some(folder) = self.shared.path.as_ref().map(|path| path.current().clone()) else {
            return;
        };
        let state = self.app.read(cx);
        let (demo, engine) = (state.mode.demo, state.engine.clone());
        let ordinary_workflow = match self.ordinary_library_workflow(cx) {
            Ok(leases) => Arc::new(leases),
            Err(error) => {
                self.show_notice(&error, cx);
                return;
            }
        };
        for path in paths {
            self.shared.uploads_running += 1;
            let (folder, engine) = (folder.clone(), engine.clone());
            let ordinary_workflow = ordinary_workflow.clone();
            cx.spawn(async move |this, cx| {
                let _ordinary_workflow = ordinary_workflow;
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
                            let worker_workflow = _ordinary_workflow.clone();
                            let receiver = runtime::spawn(async move {
                                let _ordinary_workflow = worker_workflow;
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
    context: LibraryWriteContext,
    workflow: Arc<Vec<session::OrdinaryFileLease>>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = tr_with("shared_tab.delete_title", &[("name", &entry.name)]);
    let body = tr("shared_tab.delete_body");
    window.open_alert_dialog(cx, move |alert, _, _| {
        let workflow = workflow.clone();
        let (view, entry, context) = (view.clone(), entry.clone(), context.clone());
        let cancel = Button::new("library-cancel-delete")
            .label(tr("common.cancel"))
            .on_click(|_, window, cx| window.close_dialog(cx));
        let confirm = Button::new("library-confirm-delete")
            .label(tr("common.delete"))
            .danger()
            .on_click(move |_, window, cx| {
                // The alert retains admission until closure; the actual
                // mutation acquires its own lease before launching work.
                let _ordinary_workflow = workflow.clone();
                window.close_dialog(cx);
                view.update(cx, |view, cx| {
                    view.confirm_original_library_delete(&context, entry.clone(), cx)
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
    workflow: Arc<Vec<session::OrdinaryFileLease>>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = format!("{} ({})?", tr("common.delete"), plan.files.len());
    let body = tr("shared_tab.bulk_delete_body");
    window.open_alert_dialog(cx, move |alert, _, _| {
        let workflow = workflow.clone();
        let (view, plan) = (view.clone(), plan.clone());
        let cancel = Button::new("library-cancel-bulk-delete")
            .label(tr("common.cancel"))
            .on_click(|_, window, cx| window.close_dialog(cx));
        let confirm = Button::new("library-confirm-bulk-delete")
            .label(tr("common.delete"))
            .danger()
            .on_click(move |_, window, cx| {
                // The alert retains admission until closure; the actual
                // mutation acquires its own lease before launching work.
                let _ordinary_workflow = workflow.clone();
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

    struct NoLibraryNetwork;
    impl session::Transport for NoLibraryNetwork {
        fn check(&self) -> session::BoxFuture<'_, session::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn open(
            &self,
            _: session::App,
            _: bool,
        ) -> session::BoxFuture<'_, session::Result<Option<session::OpenedTab>>> {
            panic!("library provenance must not open a Teams tab")
        }
        fn wake(&self, _: session::App) -> session::BoxFuture<'_, session::Result<()>> {
            panic!("library provenance must not wake a Teams tab")
        }
        fn diagnose(
            &self,
            _: &'static [session::App],
        ) -> session::BoxFuture<'_, session::Result<session::Diagnosis>> {
            panic!("library provenance must not diagnose a Teams tab")
        }
    }

    async fn synthetic_work_origin() -> (
        crate::app_state::AppState,
        session::Session,
        super::LibraryOrigin,
    ) {
        use crate::app_state::{AppState, Mode, Selection};
        use std::sync::Arc;
        use store::Store;
        let store = Arc::new(Store::open_in_memory().unwrap());
        crate::demo::seed(&store);
        let session = session::Session::with_transport(
            Arc::new(NoLibraryNetwork),
            session::SessionConfig {
                native_http: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let engine = Arc::new(teams_core::SyncEngine::new(
            graph::Graph::new(session.clone()),
            store.clone(),
        ));
        let mut state = AppState::new(store, Mode::default());
        state.shown = true;
        state.selection = Some(Selection::Channel("demo-channel-1-1".into()));
        state.engine = Some(engine);
        let origin = super::LibraryOrigin::capture(&state, "demo-channel-1-1")
            .expect("synthetic original Work context");
        (state, session, origin)
    }

    #[tokio::test]
    async fn library_origin_bound_to_exact_engine_store_account_channel_and_session() {
        use crate::app_state::Selection;
        use std::sync::Arc;
        use store::Store;
        let (mut state, session, origin) = synthetic_work_origin().await;
        assert!(origin.matches(&state));
        let mut wrong_epoch = origin.clone();
        wrong_epoch.org_epoch = wrong_epoch.org_epoch.wrapping_add(1);
        assert!(!wrong_epoch.matches(&state));
        let mut wrong_team = origin.clone();
        wrong_team.team = "another-team".into();
        assert!(!wrong_team.matches(&state));
        assert!(super::LibraryOrigin::capture(&state, "wrong-channel").is_none());
        state.mode.demo = true;
        assert!(!origin.matches(&state));
        state.mode.demo = false;
        state.mode.read_only = true;
        assert!(!origin.matches(&state));
        state.mode.read_only = false;
        state.mode.context = state::account_context::TeamsContext::Personal;
        assert!(!origin.matches(&state));
        state.mode.context = state::account_context::TeamsContext::Work;
        state.selection = Some(Selection::Channel("different".into()));
        assert!(!origin.matches(&state));
        state.selection = Some(Selection::Channel("demo-channel-1-1".into()));
        state.shown = false;
        assert!(!origin.matches(&state));
        state.shown = true;
        let account = state.account.clone();
        state.account = store::account::Account::named("provenance-other").unwrap();
        assert!(!origin.matches(&state));
        state.account = account;
        let engine = state.engine.clone();
        state.engine = Some(Arc::new(teams_core::SyncEngine::new(
            graph::Graph::new(session.clone()),
            state.store.clone(),
        )));
        assert!(!origin.matches(&state));
        state.engine = engine;
        let original_store = state.store.clone();
        state.store = Arc::new(Store::open_in_memory().unwrap());
        crate::demo::seed(&state.store);
        assert!(!origin.matches(&state));
        state.store = original_store;
        assert!(origin.matches(&state));
        session.revoke();
        assert!(!origin.matches(&state));
        assert!(super::LibraryOrigin::capture(&state, "demo-channel-1-1").is_none());
    }

    #[tokio::test]
    async fn library_origin_requires_fresh_matching_listing_and_clears_on_cover() {
        let (state, _session, origin) = synthetic_work_origin().await;
        let fresh = || super::LibraryOrigin::capture(&state, "demo-channel-1-1").unwrap();
        let mut demo = DemoLibrary::default();
        let mut root = demo.root("channel", "General");
        root.drive_id = "drive".into();
        root.id = "root".into();
        root.parent_item_id = Some("parent".into());
        root.e_tag = Some("v1".into());
        root.web_url = "https://contoso.sharepoint.com/sites/demo".into();
        let mut child = root.clone();
        child.id = "child".into();
        child.parent_item_id = Some("root".into());
        child.name = "Child".into();
        let mut shared = SharedState::default();
        let pending = super::PendingLibraryOrigin {
            origin: origin.clone(),
            generation: 0,
            folder: None,
        };
        shared.finish_original_library_load(0, Some(root.clone()), Some(pending));
        shared.listing = Listing::Ready(vec![child.clone()]);
        assert!(shared.original_listing_matches());
        assert_eq!(
            shared
                .path
                .as_ref()
                .unwrap()
                .original_direct_chain()
                .unwrap()
                .0
                .len(),
            1
        );
        shared.invalidate_library_generation();
        // Sort/filter generations may reuse the same actual current listing.
        assert!(shared.original_listing_matches());
        shared.path.as_mut().unwrap().enter(&child);
        assert!(!shared.original_listing_matches());
        let next = super::PendingLibraryOrigin {
            origin: origin.clone(),
            generation: shared.generation,
            folder: Some(child.folder()),
        };
        shared.finish_original_library_load(shared.generation, None, Some(next));
        assert!(shared.original_listing_matches());
        assert_eq!(
            shared
                .path
                .as_ref()
                .unwrap()
                .original_direct_chain()
                .unwrap()
                .0
                .len(),
            2
        );

        // A newly captured origin with the same IDs is not allowed to attach
        // itself to an already navigated prefix.
        let rebound = super::PendingLibraryOrigin {
            origin: fresh(),
            generation: shared.generation,
            folder: Some(child.folder()),
        };
        shared.finish_original_library_load(shared.generation, None, Some(rebound));
        assert!(!shared.original_listing_matches());
        assert!(
            shared
                .path
                .as_ref()
                .unwrap()
                .original_direct_chain()
                .is_none()
        );

        // Cover invalidates a pending original-root observation even when
        // the legacy loading state and displayed path remain unchanged.
        let mut loading = SharedState::default();
        loading.pending_library_origin = Some(super::PendingLibraryOrigin {
            origin: fresh(),
            generation: 0,
            folder: None,
        });
        loading.cover_bulk_delete_context();
        assert!(loading.pending_library_origin.is_none());
        let pending = loading.pending_library_origin.take();
        loading.finish_original_library_load(0, Some(root.clone()), pending);
        loading.listing = Listing::Ready(vec![]);
        assert!(!loading.original_listing_matches());
        assert!(
            loading
                .path
                .as_ref()
                .unwrap()
                .original_direct_chain()
                .is_none()
        );
        // A false generation likewise cannot seed a fresh path.
        let mut stale = SharedState::default();
        stale.finish_original_library_load(
            0,
            Some(root),
            Some(super::PendingLibraryOrigin {
                origin: fresh(),
                generation: 1,
                folder: None,
            }),
        );
        assert!(
            stale
                .path
                .as_ref()
                .unwrap()
                .original_direct_chain()
                .is_none()
        );
    }

    #[gpui_kit::test]
    fn library_origin_actual_callback_rejects_stale_org_cover_and_generation(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{ChannelPane, ConversationView, LibraryOrigin, PendingLibraryOrigin};
        use gpui_kit::{AppContext as _, WindowOptions};

        cx.update(gpui_kit::init);
        let (mut state, _session, _) = crate::runtime::handle().block_on(synthetic_work_origin());
        let engine = state.engine.take().unwrap();
        state.mode.demo = true;
        state.sidebar.teams = state.store.sidebar().unwrap().teams;
        let (handle, view) = cx.update(|cx| {
            let app = cx.new(|_| state);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ConversationView::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |_, _, cx| {
            view.update(cx, |view, cx| {
                // Initial rendering and pane navigation use only the demo store.
                view.select_pane(ChannelPane::Shared, cx);
                let app = view.app.clone();
                app.update(cx, |state, _| {
                    state.mode.demo = false;
                    state.engine = Some(engine.clone());
                });
                let fresh_root_load =
                    |view: &mut ConversationView, cx: &mut gpui_kit::Context<ConversationView>| {
                        view.shared.clear_original_library_origin();
                        view.shared.path = None;
                        view.shared.invalidate_library_generation();
                        view.shared.listing = Listing::Loading;
                        let generation = view.shared.generation;
                        let origin =
                            LibraryOrigin::capture(view.app.read(cx), "demo-channel-1-1").unwrap();
                        view.shared.pending_library_origin = Some(PendingLibraryOrigin {
                            origin,
                            generation,
                            folder: None,
                        });
                        generation
                    };
                let mut demo = DemoLibrary::default();
                let mut root = demo.root("channel", "General");
                root.drive_id = "drive".into();
                root.id = "root".into();
                root.parent_item_id = Some("parent".into());
                root.e_tag = Some("v1".into());
                root.web_url = "https://contoso.sharepoint.com/sites/demo".into();
                let mut child = root.clone();
                child.id = "child".into();
                child.parent_item_id = Some(root.id.clone());
                child.name = "Child".into();

                // An older result must not consume the newer pending stamp.
                let old = fresh_root_load(view, cx);
                let current = fresh_root_load(view, cx);
                view.finish_library_load(old, Ok((Some(root.clone()), vec![])), cx);
                assert!(matches!(view.shared.listing, Listing::Loading));
                assert!(view.shared.pending_library_origin.is_some());
                view.finish_library_load(
                    current,
                    Ok((Some(root.clone()), vec![child.clone()])),
                    cx,
                );
                assert_eq!(view.bound_original_library_path(cx).unwrap().1.len(), 1);

                // A direct child uses the same original context, but an
                // alias lacking its own observed tag cannot extend the prefix.
                let mut alias = child.clone();
                alias.e_tag = None;
                view.shared.path.as_mut().unwrap().enter(&alias);
                view.shared.invalidate_library_generation();
                view.shared.listing = Listing::Loading;
                let generation = view.shared.generation;
                view.shared.pending_library_origin = Some(PendingLibraryOrigin {
                    origin: view.shared.original_library_origin.clone().unwrap(),
                    generation,
                    folder: Some(alias.folder()),
                });
                view.finish_library_load(generation, Ok((None, vec![])), cx);
                assert!(view.bound_original_library_path(cx).is_none());
                assert_eq!(
                    view.shared.path.as_ref().unwrap().current(),
                    &alias.folder()
                );

                let generation = fresh_root_load(view, cx);
                view.set_covered(true, cx);
                assert!(view.shared.pending_library_origin.is_none());
                view.set_covered(false, cx);
                view.finish_library_load(generation, Ok((Some(root.clone()), vec![])), cx);
                assert!(matches!(view.shared.listing, Listing::Ready(_)));
                assert!(view.bound_original_library_path(cx).is_none());

                // Use the real foreground epoch transitions, with the
                // synthetic engine removed while foreground work is triggered.
                let generation = fresh_root_load(view, cx);
                app.update(cx, |state, cx| {
                    state.engine = None;
                    state.mode.demo = true;
                    state.set_shown(false, cx);
                    state.set_shown(true, cx);
                    state.mode.demo = false;
                    state.engine = Some(engine.clone());
                });
                view.finish_library_load(generation, Ok((Some(root.clone()), vec![])), cx);
                assert!(view.bound_original_library_path(cx).is_none());

                // Only a new root observation can recover a cleared context.
                let generation = fresh_root_load(view, cx);
                view.finish_library_load(generation, Ok((Some(root), vec![child])), cx);
                assert_eq!(view.bound_original_library_path(cx).unwrap().1.len(), 1);
                // Any deferred view work runs in demo mode, with no engine.
                app.update(cx, |state, _| {
                    state.engine = None;
                    state.mode.demo = true;
                });
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn folder_upload_input_is_bound_to_exact_ready_origin_and_idle_mutation_context(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{
            AccessPanel, AccessPanelState, BulkDeleteCancellation, ChannelPane, ConversationView,
            FolderArchiveContext, LibraryOrigin, PendingFolderArchive, PendingLibraryOrigin,
        };
        use crate::app_state::Selection;
        use gpui_kit::{AppContext as _, WindowOptions};
        use std::sync::{Arc, atomic::AtomicBool};
        use store::{ChannelRecord, TeamRecord};

        const TEAM: &str = "01234567-89ab-cdef-0123-456789abcdef";
        const CHANNEL: &str = "19:abc_def-123@thread.tacv2";
        cx.update(gpui_kit::init);
        let (mut state, _session, _) = crate::runtime::handle().block_on(synthetic_work_origin());
        state
            .store
            .upsert_teams(&[TeamRecord {
                id: TEAM.into(),
                name: "Synthetic".into(),
            }])
            .unwrap();
        state
            .store
            .upsert_channels(&[ChannelRecord {
                id: CHANNEL.into(),
                team_id: TEAM.into(),
                name: "General".into(),
                membership_type: None,
                last_message_at: None,
                unread: false,
            }])
            .unwrap();
        state.selection = Some(Selection::Channel(CHANNEL.into()));
        state.sidebar.teams = state.store.sidebar().unwrap().teams;
        let engine = state.engine.take().unwrap();
        let restricted = crate::runtime::handle()
            .block_on(session::Session::with_transport(
                Arc::new(NoLibraryNetwork),
                session::SessionConfig {
                    native_http: true,
                    apps: &session::App::PERSONAL,
                    ..Default::default()
                },
            ))
            .unwrap();
        let restricted_engine = Arc::new(teams_core::SyncEngine::new(
            graph::Graph::new(restricted),
            state.store.clone(),
        ));
        state.mode.demo = true;
        let (handle, view) = cx.update(|cx| {
            let app = cx.new(|_| state);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ConversationView::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |_, _, cx| {
            view.update(cx, |view, cx| {
                view.select_pane(ChannelPane::Shared, cx);
                let app = view.app.clone();
                app.update(cx, |state, _| {
                    state.mode.demo = false;
                    state.engine = Some(engine.clone());
                });
                let mut demo = DemoLibrary::default();
                let mut root = demo.root("channel", "General");
                root.drive_id = "drive".into();
                root.id = "root".into();
                root.parent_item_id = Some("parent".into());
                root.e_tag = Some("v1".into());
                root.web_url = "https://contoso.sharepoint.com/sites/demo".into();

                // Simulate only the callback, from the exact current Work
                // origin. No real library or token acquisition occurs.
                let finish_root =
                    |view: &mut ConversationView, cx: &mut gpui_kit::Context<ConversationView>| {
                        view.shared.clear_original_library_origin();
                        view.shared.path = None;
                        view.shared.invalidate_library_generation();
                        view.shared.listing = Listing::Loading;
                        let generation = view.shared.generation;
                        view.shared.pending_library_origin = Some(PendingLibraryOrigin {
                            origin: LibraryOrigin::capture(view.app.read(cx), CHANNEL).unwrap(),
                            generation,
                            folder: None,
                        });
                        view.finish_library_load(generation, Ok((Some(root.clone()), vec![])), cx);
                    };
                app.update(cx, |state, _| state.engine = Some(restricted_engine));
                finish_root(view, cx);
                // General native provenance is not enough: the same
                // Work-native guard as Core must admit the original scope.
                assert!(view.bound_original_library_path(cx).is_some());
                assert!(view.capture_folder_upload_input(cx).is_none());
                app.update(cx, |state, _| state.engine = Some(engine.clone()));
                finish_root(view, cx);
                let input = view.capture_folder_upload_input(cx).unwrap();
                assert_eq!(input.strict_chain.len(), 1);
                assert!(view.folder_upload_input_current(&input, cx));
                view.shared.pending_library_origin = Some(PendingLibraryOrigin {
                    origin: LibraryOrigin::capture(view.app.read(cx), CHANNEL).unwrap(),
                    generation: view.shared.generation,
                    folder: Some(root.folder()),
                });
                assert!(!view.folder_upload_input_current(&input, cx));
                view.shared.pending_library_origin = None;

                // Every current known competitor is independently rejected.
                view.shared.uploads_running = 1;
                assert!(!view.folder_upload_input_current(&input, cx));
                assert!(view.capture_folder_upload_input(cx).is_none());
                view.shared.uploads_running = 0;
                view.shared.creations_running = 1;
                assert!(!view.folder_upload_input_current(&input, cx));
                view.shared.creations_running = 0;
                view.shared.mutation_running = Some(view.shared.generation);
                assert!(!view.folder_upload_input_current(&input, cx));
                view.shared.mutation_running = None;
                view.shared.new_folder_open = true;
                assert!(!view.folder_upload_input_current(&input, cx));
                view.shared.new_folder_open = false;
                view.shared.rename_entry = Some(root.clone());
                assert!(!view.folder_upload_input_current(&input, cx));
                view.shared.rename_entry = None;
                view.shared.bulk_delete_progress = Some((0, 1));
                assert!(!view.folder_upload_input_current(&input, cx));
                view.shared.bulk_delete_progress = None;
                view.shared.bulk_delete_cancel = Some(BulkDeleteCancellation {
                    flag: Arc::new(AtomicBool::new(false)),
                    engine: Arc::downgrade(&engine),
                    original: None,
                });
                assert!(!view.folder_upload_input_current(&input, cx));
                view.shared.bulk_delete_cancel = None;
                view.shared.pending_folder_archive = Some(PendingFolderArchive {
                    flag: Arc::new(AtomicBool::new(false)),
                    permit: None,
                    preparation: None,
                });
                assert!(!view.folder_upload_input_current(&input, cx));
                view.shared.pending_folder_archive = None;
                view.shared.access_overview = Some(AccessPanel {
                    context: FolderArchiveContext {
                        conversation: CHANNEL.into(),
                        folder: root.folder(),
                        entry: root.clone(),
                        index: 0,
                        generation: view.shared.generation,
                        org_epoch: view.app.read(cx).org_visibility_epoch(),
                        demo: false,
                        engine: Some(Arc::downgrade(&engine)),
                    },
                    cancelled: Arc::new(AtomicBool::new(false)),
                    session_guard: None,
                    state: AccessPanelState::Loading,
                });
                assert!(!view.folder_upload_input_current(&input, cx));
                view.shared.access_overview = None;
                view.shared.selected.insert(0);
                assert!(!view.folder_upload_input_current(&input, cx));
                view.shared.selected.clear();
                assert!(view.folder_upload_input_current(&input, cx));

                // Local changes still invalidate an older captured operation
                // even when the displayed library's own proof survives.
                view.shared.invalidate_library_generation();
                assert!(!view.folder_upload_input_current(&input, cx));
                let next = view.capture_folder_upload_input(cx).unwrap();
                assert!(view.folder_upload_input_current(&next, cx));
                view.shared.uploads_running = 1;
                assert!(!view.reset_folder_upload_path(cx));
                view.shared.uploads_running = 0;
                assert!(view.reset_folder_upload_path(cx));
                assert!(view.shared.path.is_none());
                assert!(!view.reset_folder_upload_path(cx));
                assert!(!view.folder_upload_input_current(&next, cx));
                assert!(view.capture_folder_upload_input(cx).is_none());
                // Only another fresh root callback can establish eligibility.
                finish_root(view, cx);
                assert!(!view.folder_upload_input_current(&next, cx));
                assert!(view.capture_folder_upload_input(cx).is_some());

                // A live original context cannot be rebound to a different
                // account, store, or a fresh epoch on the very same engine.
                let original = view.library_write_context(cx).unwrap();
                assert!(original.session_owner_current(view.app.read(cx)));
                let account = view.app.read(cx).account.clone();
                app.update(cx, |state, _| {
                    state.account = store::account::Account::named("folder-context-other").unwrap();
                });
                assert!(!original.session_owner_current(view.app.read(cx)));
                app.update(cx, |state, _| state.account = account);
                let store = view.app.read(cx).store.clone();
                app.update(cx, |state, _| {
                    state.store = Arc::new(store::Store::open_in_memory().unwrap())
                });
                assert!(!original.session_owner_current(view.app.read(cx)));
                app.update(cx, |state, _| state.store = store);
                assert!(original.session_owner_current(view.app.read(cx)));
                let cancelled = Arc::new(AtomicBool::new(false));
                view.shared.bulk_delete_cancel = Some(BulkDeleteCancellation {
                    flag: cancelled.clone(),
                    engine: Arc::downgrade(&engine),
                    original: Some(original.clone()),
                });
                view.shared.ordinary_editor_context = Some(original.clone());
                view.shared.ordinary_editor_workflow = Some(vec![]);
                view.shared.new_folder_open = true;
                engine.remote().session().end_token_cooldowns();
                assert!(!original.session_owner_current(view.app.read(cx)));
                view.cancel_bulk_delete_if_session_changed(cx);
                assert!(cancelled.load(Ordering::Acquire));
                assert!(view.shared.ordinary_editor_context.is_none());
                assert!(view.shared.ordinary_editor_workflow.is_none());

                // Restore demo/no-engine before any deferred view work runs.
                app.update(cx, |state, _| {
                    state.engine = None;
                    state.mode.demo = true;
                });
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn ordinary_library_picker_rejects_stale_generation_cover_and_org_reentry(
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
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.select_pane(ChannelPane::Shared, cx);
                assert!(view.ordinary_library_workflow(cx).unwrap().is_empty());
                view.open_name_input(None, window, cx);
                assert!(view.shared.ordinary_editor_workflow.is_some());
                assert!(view.shared.ordinary_editor_context.is_some());
                assert!(view.close_new_folder(cx));
                assert!(view.shared.ordinary_editor_workflow.is_none());
                assert!(view.shared.ordinary_editor_context.is_none());
                let original = view.upload_picker_context(cx).unwrap();
                let entry = match &view.shared.listing { Listing::Ready(entries) => entries.iter().find(|entry| !entry.is_folder()).unwrap().clone(), _ => panic!("demo not ready") };
                assert!(view.upload_picker_context_current(&original, cx));
                view.shared.invalidate_library_generation();
                assert!(!view.upload_picker_context_current(&original, cx));
                view.confirm_original_library_delete(&original, entry.clone(), cx);
                assert!(matches!(&view.shared.listing, Listing::Ready(entries) if entries.contains(&entry)));
                view.open_name_input(None, window, cx);
                assert!(view.shared.ordinary_editor_context.is_some());
                let next = view.upload_picker_context(cx).unwrap();
                view.set_covered(true, cx);
                assert!(view.shared.ordinary_editor_context.is_none());
                assert!(view.shared.ordinary_editor_workflow.is_none());
                assert!(!view.upload_picker_context_current(&next, cx));
                view.set_covered(false, cx);
                assert!(!view.upload_picker_context_current(&next, cx));
                let org = view.upload_picker_context(cx).unwrap();
                let app = view.app.clone();
                app.update(cx, |state, cx| state.set_shown(false, cx));
                assert!(!view.upload_picker_context_current(&org, cx));
                app.update(cx, |state, cx| state.set_shown(true, cx));
                assert!(!view.upload_picker_context_current(&org, cx));
                assert!(view.upload_picker_context(cx).is_some());
            });
        }).unwrap();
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
            original: None,
        });
        state.set_query("changed".into());
        assert!(token.load(Ordering::Acquire));
        let next = Arc::new(AtomicBool::new(false));
        state.bulk_delete_cancel = Some(super::BulkDeleteCancellation {
            flag: next.clone(),
            engine: super::Weak::new(),
            original: None,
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
                    original: None,
                });
                let app = view.app.clone();
                app.update(cx, |state, _| state.selection = None);
                view.on_app_event(&app, &AppEvent::Selection, window, cx);
                assert!(token.load(Ordering::Acquire));

                let next = Arc::new(AtomicBool::new(false));
                view.shared.bulk_delete_cancel = Some(super::BulkDeleteCancellation {
                    flag: next.clone(),
                    engine: super::Weak::new(),
                    original: None,
                });
                view.enter_draft(window, cx);
                assert!(next.load(Ordering::Acquire));

                let changed = Arc::new(AtomicBool::new(false));
                view.shared.bulk_delete_cancel = Some(super::BulkDeleteCancellation {
                    flag: changed.clone(),
                    engine: super::Weak::new(),
                    original: None,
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
