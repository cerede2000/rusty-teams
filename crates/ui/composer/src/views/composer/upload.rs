use super::*;

use super::DEMO_FAILURE_STEP;
use super::DEMO_UPLOAD_STEP;
use super::DEMO_UPLOAD_STEPS;
use super::IMAGE_TOKEN_PREFIX;
use super::UploadEvent;
use super::UploadHandle;

use super::super::attachment_tray::{
    Destination, DoneFile, JobKind, LoadedFile, MAX_ATTACHMENTS, PasteAction, UploadJob,
    UploadResult, names_of, paste_action, pasted_image_name, prepare_fetched_image,
    prepare_pasted_image, read_attachment,
};
use crate::remote_image::RemoteImage;
use crate::runtime;
use gpui_kit::component::input::InlineToken;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Weak;
use teams_core::{
    Edit, FileReference, OBJECT_MARK, PastedHtml, TABLE_MARK, UploadedFile, data_url_image,
    has_markdown,
};

#[cfg(not(test))]
fn clipboard_html() -> Option<String> {
    arboard::Clipboard::new().ok()?.get().html().ok()
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_CLIPBOARD_HTML: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

use crate::i18n::{tr, tr_with};
#[cfg(test)]
use arboard as _;

#[cfg(test)]
fn clipboard_html() -> Option<String> {
    TEST_CLIPBOARD_HTML.with(|html| html.borrow().clone())
}

pub(super) fn image_token(id: u64) -> InlineToken {
    InlineToken::new(format!("{IMAGE_TOKEN_PREFIX}{id}"), OBJECT_MARK.to_string()).block()
}

pub(super) fn image_id(token: &InlineToken) -> Option<u64> {
    token.id().strip_prefix(IMAGE_TOKEN_PREFIX)?.parse().ok()
}

impl AttachmentOwnerProof {
    fn matches(&self, file: &UploadedFile) -> bool {
        self.drive_id == file.drive_id
            && self.item_id == file.item_id
            && self.e_tag == file.etag
            && self.home_drive == file.home_drive
    }

    fn resolve(
        &self,
        state: &AppState,
    ) -> Option<(
        Arc<crate::backend::Engine>,
        teams_core::AttachmentWorkflowEpoch,
    )> {
        let store = self.store.upgrade()?;
        // Never issue a discard from an engine belonging to a now-hidden
        // or different account. Its proven original store can queue it.
        if !state.shown
            || state.mode.demo
            || state.mode.read_only
            || state.mode.context != state::account_context::TeamsContext::Work
            || self.account.as_deref() != state.account.name()
            || !Arc::ptr_eq(&store, &state.store)
        {
            return None;
        }
        let current = state.engine.as_ref()?;
        if !Arc::ptr_eq(current.store(), &store) {
            return None;
        }
        if let Some(engine) = self.engine.as_ref().and_then(Weak::upgrade)
            && Arc::ptr_eq(&engine, current)
        {
            return self
                .session
                .as_ref()
                .filter(|epoch| current.attachment_workflow_epoch_current(epoch, self.home_drive))
                .map(|epoch| (current.clone(), epoch.clone()));
        }
        // A verified Work reconnect may adopt a non-home file from its
        // exact same store. Home files require the original separately
        // proven home owner, or a fresh trusted draft restore.
        if self.home_drive {
            return None;
        }
        let epoch = current.capture_attachment_workflow_epoch().ok()?;
        Some((current.clone(), epoch))
    }
}

/// A known discarded item may be durably queued to its verified original
/// Store, but only when it is not a home-drive item whose separate owner
/// has not been proven. Never attempt remote deletion on a stale session.
fn defer_unavailable_cleanup(file: &UploadedFile, store: Option<Arc<store::Store>>) {
    if !file.home_drive
        && !file.drive_id.is_empty()
        && !file.item_id.is_empty()
        && !matches!(file.etag.trim(), "" | "*")
        && !file.etag.chars().any(char::is_control)
        && let Some(store) = store
    {
        let discard = store::DiscardedUpload {
            drive_id: file.drive_id.clone(),
            item_id: file.item_id.clone(),
            etag: file.etag.clone(),
        };
        if store.queue_discard(&discard).is_ok() {
            app_base::diagnostics::record(
                "attachments: cleanup deferred to verified original store".to_owned(),
            );
            return;
        }
    }
    app_base::diagnostics::record(
        "attachments: cleanup skipped because original live owner is unavailable".to_owned(),
    );
}

/// An explicitly discarded, proven original file only. The worker keeps
/// the exact epoch and store captured by the UI and rechecks them before
/// the Core method repeats the guard after its discard lock.
fn discard_verified_attachment(
    engine: Arc<crate::backend::Engine>,
    file: UploadedFile,
    epoch: teams_core::AttachmentWorkflowEpoch,
    store: Weak<store::Store>,
    inherited: Option<Arc<Vec<teams_core::OrdinaryFileLease>>>,
) {
    if file.drive_id.is_empty()
        || file.item_id.is_empty()
        || matches!(file.etag.trim(), "" | "*")
        || file.etag.chars().any(char::is_control)
    {
        defer_unavailable_cleanup(&file, None);
        return;
    }
    let ordinary = inherited.or_else(|| engine.begin_ordinary_file_workflow().ok().map(Arc::new));
    drop(runtime::spawn(async move {
        let _ordinary = ordinary;
        if !store
            .upgrade()
            .is_some_and(|owner| Arc::ptr_eq(&owner, engine.store()))
            || !engine.attachment_workflow_epoch_current(&epoch, file.home_drive)
        {
            defer_unavailable_cleanup(&file, store.upgrade());
            return;
        }
        let _ = engine.discard_attachment_with_epoch(&file, &epoch).await;
    }));
}

impl UploadWorkflow {
    fn same_account_store(&self, state: &AppState) -> bool {
        !state.mode.demo
            && state.mode.context == state::account_context::TeamsContext::Work
            && self.account.as_deref() == state.account.name()
            && self
                .store
                .upgrade()
                .is_some_and(|store| Arc::ptr_eq(&store, &state.store))
    }

    fn live_session(&self) -> bool {
        self.store
            .upgrade()
            .is_some_and(|store| Arc::ptr_eq(&store, self.engine.store()))
            && self
                .engine
                .attachment_workflow_epoch_current(&self.session, false)
    }

    fn matches_current_owner(&self, state: &AppState) -> bool {
        state.shown
            && !state.mode.read_only
            && self.same_account_store(state)
            && self.live_session()
            && state
                .engine
                .as_ref()
                .is_some_and(|engine| Arc::ptr_eq(engine, &self.engine))
    }

    fn discard_known(&self, file: UploadedFile, live_owner: bool) {
        if live_owner && self.live_session() {
            discard_verified_attachment(
                self.engine.clone(),
                file,
                self.session.clone(),
                self.store.clone(),
                Some(self.ordinary.clone()),
            );
        } else {
            defer_unavailable_cleanup(&file, self.store.upgrade());
        }
    }
}

#[derive(Clone)]
pub(super) struct AttachmentPickerContext {
    identity: Arc<()>,
    conversation: Option<String>,
    thread: Option<String>,
    org_epoch: usize,
    demo: bool,
    mode: state::account_context::TeamsContext,
    account: Option<String>,
    store: Weak<store::Store>,
    engine: Option<Weak<crate::backend::Engine>>,
    session: Option<teams_core::SessionEpochGuard>,
}

/// Refusing a share must retain the already-uploaded identity: retry is
/// sharing only, never an implicit re-upload of the existing bytes.
fn refused_file_job(job: &UploadJob) -> UploadResult {
    match &job.kind {
        JobKind::Upload => UploadResult::Failed,
        JobKind::Share(uploaded) => UploadResult::ShareFailed(uploaded.clone()),
    }
}

impl Composer {
    pub fn carry_images_into(&mut self, conversation_id: String) {
        self.carry_images_into = Some(conversation_id);
    }
    fn remember_attachment_owner(&mut self, file: &UploadedFile, owner: &UploadWorkflow) {
        self.attachment_owners.retain(|proof| !proof.matches(file));
        self.attachment_owners.push(AttachmentOwnerProof {
            drive_id: file.drive_id.clone(),
            item_id: file.item_id.clone(),
            e_tag: file.etag.clone(),
            home_drive: file.home_drive,
            account: owner.account.clone(),
            store: owner.store.clone(),
            engine: Some(Arc::downgrade(&owner.engine)),
            session: Some(owner.session.clone()),
        });
    }

    /// The caller has just restored a draft read from this exact account's
    /// local Store. Never infer ownership from an arbitrary Outgoing value.
    pub(super) fn remember_stored_attachment_owners(&mut self, cx: &App) {
        let state = self.app.read(cx);
        if state.mode.demo || state.mode.context != state::account_context::TeamsContext::Work {
            return;
        }
        let owner = state
            .engine
            .as_ref()
            .filter(|engine| Arc::ptr_eq(engine.store(), &state.store))
            .and_then(|engine| {
                engine
                    .capture_attachment_workflow_epoch()
                    .ok()
                    .map(|epoch| (Arc::downgrade(engine), epoch))
            });
        for item in self.tray.items() {
            if let Some(file) = self.tray.uploaded_file(item.id) {
                // This restore is from the exact current account's store,
                // so its provenance supersedes an old in-memory record.
                self.attachment_owners.retain(|proof| !proof.matches(&file));
                self.attachment_owners.push(AttachmentOwnerProof {
                    drive_id: file.drive_id,
                    item_id: file.item_id,
                    e_tag: file.etag,
                    home_drive: file.home_drive,
                    account: state.account.name().map(str::to_owned),
                    store: Arc::downgrade(&state.store),
                    engine: owner.as_ref().map(|(engine, _)| engine.clone()),
                    session: owner.as_ref().map(|(_, guard)| guard.clone()),
                });
            }
        }
    }

    pub(super) fn prune_attachment_owners(&mut self) {
        let present: Vec<_> = self
            .tray
            .items()
            .iter()
            .filter_map(|item| self.tray.uploaded_file(item.id))
            .collect();
        self.attachment_owners
            .retain(|proof| present.iter().any(|file| proof.matches(file)));
    }

    pub(super) fn discard_uploaded(&mut self, files: Vec<UploadedFile>, cx: &App) {
        for file in files {
            let proof = self
                .attachment_owners
                .iter()
                .position(|proof| proof.matches(&file))
                .map(|index| self.attachment_owners.swap_remove(index));
            if let Some(proof) = proof {
                if let Some((engine, epoch)) = proof.resolve(self.app.read(cx)) {
                    discard_verified_attachment(engine, file, epoch, proof.store.clone(), None);
                } else {
                    defer_unavailable_cleanup(&file, proof.store.upgrade());
                }
            } else {
                // No proof of the owner; do not queue or delete on a guess.
                defer_unavailable_cleanup(&file, None);
            }
        }
    }
    pub(super) fn discard_uploaded_with_owners(
        &mut self,
        files: Vec<UploadedFile>,
        mut owners: Vec<(UploadedFile, Arc<UploadWorkflow>)>,
        cx: &App,
    ) {
        for file in files {
            if let Some(index) = owners.iter().position(|(uploaded, _)| uploaded == &file) {
                let (_, owner) = owners.swap_remove(index);
                self.attachment_owners.retain(|proof| !proof.matches(&file));
                owner.discard_known(file, owner.matches_current_owner(self.app.read(cx)));
            } else {
                // A completed attachment must use verified old provenance,
                // not whichever engine the user is currently viewing.
                self.discard_uploaded(vec![file], cx);
            }
        }
    }

    fn attachment_workflow(&self, cx: &App) -> Result<Vec<teams_core::OrdinaryFileLease>, String> {
        let state = self.app.read(cx);
        if state.mode.demo {
            return Ok(Vec::new());
        }
        // Offline/new-chat images may still be read locally. Actual file
        // upload requires an engine and reserves again before its worker.
        let Some(engine) = state.engine.as_ref() else {
            return Ok(Vec::new());
        };
        engine
            .begin_ordinary_file_workflow()
            .map_err(|error| state::notice::short_error(&error))
    }

    pub(super) fn attachment_picker_context(&self, cx: &App) -> Option<AttachmentPickerContext> {
        let state = self.app.read(cx);
        if self.editing.is_some() || !state.shown || state.mode.read_only {
            return None;
        }
        let session = if state.mode.demo {
            None
        } else if let Some(engine) = state.engine.as_ref() {
            if !Arc::ptr_eq(engine.store(), &state.store) {
                return None;
            }
            let session = engine.remote().session();
            Some(session.epoch_guard(session.cache_key())?)
        } else if let Some(session) = state.personal_session.as_ref() {
            Some(session.epoch_guard(session.cache_key())?)
        } else {
            None
        };
        Some(AttachmentPickerContext {
            identity: self.attachment_picker_identity.clone(),
            conversation: self.conversation_id.clone(),
            thread: self.draft_thread.clone(),
            org_epoch: state.org_visibility_epoch(),
            demo: state.mode.demo,
            mode: state.mode.context,
            account: state.account.name().map(str::to_owned),
            store: Arc::downgrade(&state.store),
            engine: state.engine.as_ref().map(Arc::downgrade),
            session,
        })
    }

    pub(super) fn attachment_picker_context_current(
        &self,
        original: &AttachmentPickerContext,
        cx: &App,
    ) -> bool {
        let Some(current) = self.attachment_picker_context(cx) else {
            return false;
        };
        Arc::ptr_eq(&original.identity, &current.identity)
            && original.conversation == current.conversation
            && original.thread == current.thread
            && original.org_epoch == current.org_epoch
            && original.demo == current.demo
            && original.mode == current.mode
            && original.account == current.account
            && Weak::ptr_eq(&original.store, &current.store)
            && original.store.strong_count() > 0
            && match (&original.engine, &current.engine) {
                (None, None) => true,
                (Some(previous), Some(now)) => {
                    Weak::ptr_eq(previous, now) && previous.strong_count() > 0
                }
                _ => false,
            }
            && match (&original.session, &current.session) {
                (None, None) => true,
                (Some(previous), Some(now)) => {
                    previous.is_current()
                        && now.is_current()
                        && previous.expected_key() == now.expected_key()
                }
                _ => false,
            }
    }

    pub(super) fn live_image_ids(&self, cx: &App) -> Vec<u64> {
        self.input
            .read(cx)
            .tokens()
            .iter()
            .filter_map(|span| image_id(span.token()))
            .filter(|id| self.tray.image(*id).is_some())
            .collect()
    }
    pub(super) fn image_token_range(&self, id: u64, cx: &App) -> Option<Range<usize>> {
        self.input
            .read(cx)
            .tokens()
            .iter()
            .find(|span| image_id(span.token()) == Some(id))
            .map(|span| span.range())
    }
    pub(super) fn remove_orphan_image_tokens(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let edits: Vec<Edit> = self
            .input
            .read(cx)
            .tokens()
            .iter()
            .filter(|span| image_id(span.token()).is_some_and(|id| self.tray.image(id).is_none()))
            .map(|span| (span.range(), String::new()))
            .collect();
        if !edits.is_empty() {
            self.input
                .update(cx, |state, cx| state.apply_edits(&edits, window, cx));
        }
    }
    pub(super) fn remove_image_token(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(range) = self.image_token_range(id, cx) else {
            return;
        };
        self.input.update(cx, |state, cx| {
            state.set_selected_range(range, cx);
            state.replace("", window, cx);
        });
    }
    pub(super) fn insert_image_token(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.input.read(cx);
        let value = state.value().to_string();
        let selection = state.selected_range();
        let mut offset = self
            .pending_anchors
            .remove(&id)
            .unwrap_or(selection.end)
            .min(value.len());
        while !value.is_char_boundary(offset) {
            offset -= 1;
        }
        if value == self.draft.text() && self.draft.in_code(offset) {
            offset = value.len();
        }
        if let Some(span) = state
            .tokens()
            .iter()
            .find(|span| span.range().start < offset && offset < span.range().end)
        {
            offset = span.range().end;
        }
        let length = OBJECT_MARK.len_utf8();
        let after = |position: usize| {
            if position >= offset {
                position + length
            } else {
                position
            }
        };
        let inserted = self.input.update(cx, |state, cx| {
            let inserted = state
                .replace_range_with_token(offset..offset, image_token(id), window, cx)
                .is_ok();
            if inserted {
                state.set_selected_range(after(selection.start)..after(selection.end), cx);
            }
            inserted
        });
        if !inserted {
            return;
        }
        for (other, anchor) in self.pending_anchors.iter_mut() {
            if *anchor > offset || (*anchor == offset && *other > id) {
                *anchor += length;
            }
        }
        self.previous_value = self.input.read(cx).value().to_string();
    }
    pub(super) fn destination(&self, cx: &App) -> Destination {
        match Destination::of(self.conversation_id.as_deref(), &self.app.read(cx).store) {
            Destination::Chat if self.files_refused(cx) => Destination::ExternalChat,
            destination => destination,
        }
    }
    pub(super) fn files_refused(&self, cx: &App) -> bool {
        self.conversation_id
            .as_deref()
            .is_some_and(|chat_id| self.app.read(cx).chat_has_external_member(chat_id))
    }
    pub(super) fn cancel_uploads(&mut self) -> Vec<(UploadedFile, Arc<UploadWorkflow>)> {
        let mut owners = Vec::new();
        for (id, handle) in std::mem::take(&mut self.uploads) {
            let uploaded = self.tray.uploaded_file(id);
            if let (Some(file), Some(owner)) = (uploaded, handle.cancel()) {
                owners.push((file, owner));
            }
        }
        owners
    }
    pub fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(original) = self.attachment_picker_context(cx) else {
            return;
        };
        let ordinary = match self.attachment_workflow(cx) {
            Ok(leases) => leases,
            Err(error) => {
                self.tray.set_notice(error);
                cx.notify();
                return;
            }
        };
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let _ordinary_workflow = ordinary;
            if let Ok(Ok(Some(paths))) = receiver.await {
                this.update_in(cx, |this, window, cx| {
                    if this.attachment_picker_context_current(&original, cx) {
                        this.add_paths(paths, window, cx);
                    } else {
                        this.tray.set_notice(tr("shared_tab.item_changed"));
                        cx.notify();
                    }
                })
                .ok();
            }
        })
        .detach();
    }
    pub fn add_paths(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_some() || paths.is_empty() {
            return;
        }
        let Some(original) = self.attachment_picker_context(cx) else {
            return;
        };
        let ordinary = match self.attachment_workflow(cx) {
            Ok(leases) => Arc::new(leases),
            Err(error) => {
                self.tray.set_notice(error);
                cx.notify();
                return;
            }
        };
        let ids = self.add_pending(&names_of(&paths), cx);
        for (id, path) in ids.into_iter().zip(paths) {
            let ordinary = ordinary.clone();
            let original = original.clone();
            cx.spawn_in(window, async move |this, cx| {
                let _ordinary_workflow = ordinary;
                let loaded = cx
                    .background_executor()
                    .spawn(async move { read_attachment(&path) })
                    .await;
                this.update_in(cx, |this, window, cx| {
                    if this.attachment_picker_context_current(&original, cx) {
                        this.finish_reading(id, loaded, window, cx);
                    } else if this.tray.is_reading(id) {
                        this.pending_anchors.remove(&id);
                        this.tray.fail_reading(id, tr("shared_tab.item_changed"));
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }
    /// Loading a proposal drops the pictures in the tray and keeps its file chips.
    pub fn has_room_for_proposal(&mut self, needed: usize, cx: &mut Context<Self>) -> bool {
        cx.notify();
        self.tray.check_room(needed)
    }
    pub fn add_proposal_files(&mut self, files: &[mcp::ProposalFile], cx: &mut Context<Self>) {
        self.make_room(files.len(), cx);
        for file in files {
            if let Some(job) = self
                .tray
                .add_document(file.name.clone(), file.bytes.clone())
            {
                self.start_upload(job, cx);
            }
        }
    }

    pub(super) fn make_room(&mut self, needed: usize, cx: &App) {
        if self.tray.items().len() + needed > MAX_ATTACHMENTS {
            let referenced: Vec<u64> = self
                .input
                .read(cx)
                .tokens()
                .iter()
                .filter_map(|span| image_id(span.token()))
                .collect();
            self.tray.discard_images_except(&referenced);
        }
    }
    pub(super) fn add_pending(&mut self, names: &[String], cx: &App) -> Vec<u64> {
        self.make_room(names.len(), cx);
        let ids = self.tray.add_pending(names);
        let anchor = self.selection(cx).end;
        self.pending_anchors
            .extend(ids.iter().map(|id| (*id, anchor)));
        ids
    }
    pub(super) fn add_pasted_image(
        &mut self,
        pasted: Image,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids = self.add_pending(&[pasted_image_name()], cx);
        cx.notify();
        let Some(&id) = ids.first() else {
            return;
        };
        let destination = self.destination(cx);
        cx.spawn_in(window, async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { prepare_pasted_image(pasted, destination) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.finish_reading(id, loaded, window, cx)
            })
            .ok();
        })
        .detach();
    }
    pub(super) fn insert_remote_image(
        &mut self,
        image: RemoteImage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.make_room(1, cx);
        if let Some(id) = self.tray.add_remote(image) {
            self.insert_image_token(id, window, cx);
        }
        self.focus(window, cx);
        cx.notify();
    }
    pub(super) fn paste(
        &mut self,
        item: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.editing.is_none() {
            match paste_action(item) {
                PasteAction::Text => {}
                PasteAction::Files(paths) => {
                    self.add_paths(paths, window, cx);
                    return true;
                }
                PasteAction::Image(pasted) => {
                    if let Some(text) = item.text().filter(|text| !text.trim().is_empty()) {
                        if self.draft.in_code(self.selection(cx).start) || self.in_table(window, cx)
                        {
                            return false;
                        }
                        self.paste_rich(text, Some(pasted), window, cx);
                    } else {
                        self.add_pasted_image(pasted, window, cx);
                    }
                    return true;
                }
            }
        }
        let Some(text) = item.text() else {
            self.paste_html_without_text(false, window, cx);
            return true;
        };
        if text.contains([OBJECT_MARK, TABLE_MARK, CUSTOM_EMOJI_MARK]) {
            let cleaned = text.replace([OBJECT_MARK, TABLE_MARK, CUSTOM_EMOJI_MARK], "");
            self.input
                .update(cx, |state, cx| state.replace(cleaned, window, cx));
            return true;
        }
        if self.draft.in_code(self.selection(cx).start) {
            return false;
        }
        if let Some(lines) = Self::copied_lines(item, &text) {
            let cursor = self.draft.paste_lines(self.selection(cx), &lines);
            self.commit(Some(cursor), window, cx);
            return true;
        }
        if self.in_table(window, cx) || self.app.read(cx).markdown_mode {
            return false;
        }
        self.paste_rich(text, None, window, cx);
        true
    }

    /// Reads the clipboard's HTML off the UI thread, so gpui can still answer when it owns the
    /// clipboard.
    fn with_clipboard_html(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        paste: impl FnOnce(&mut Self, Option<String>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let earlier = self.paste.take();
        self.paste = Some(cx.spawn_in(window, async move |this, cx| {
            if let Some(earlier) = earlier {
                earlier.await;
            }
            let html = cx
                .background_executor()
                .spawn(async { clipboard_html() })
                .await;
            this.update_in(cx, |this, window, cx| paste(this, html, window, cx))
                .ok();
        }));
    }

    fn paste_rich(
        &mut self,
        text: String,
        image_fallback: Option<Image>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_clipboard_html(window, cx, move |this, html, window, cx| {
            // Keep structured HTML such as a table with a bitmap preview. For
            // image-only HTML, prefer the local clipboard image over its URL.
            let markdown_mode = this.app.read(cx).markdown_mode;
            let pasted = html
                .as_deref()
                .filter(|_| !markdown_mode)
                .and_then(Draft::from_pasted_html)
                .filter(|pasted| {
                    (this.editing.is_none() && image_fallback.is_none()) || pasted.has_text()
                });
            if let Some(pasted) = pasted {
                this.insert_pasted_html(&pasted, window, cx);
                return;
            }
            if this.editing.is_none()
                && let Some(image) = image_fallback
            {
                this.add_pasted_image(image, window, cx);
                return;
            }
            let text = text.replace("\r\n", "\n");
            this.pasted_markdown = (!markdown_mode && has_markdown(&text)).then(|| text.clone());
            this.input
                .update(cx, |state, cx| state.replace(text, window, cx));
        });
    }

    /// Some tools put only HTML on the clipboard, like `Set-Clipboard -AsHtml` in PowerShell.
    pub(super) fn paste_html_without_text(
        &mut self,
        only_text: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cell = self.focused_cell_input(window, cx);
        self.with_clipboard_html(window, cx, move |this, html, window, cx| {
            let Some(html) = html else {
                return;
            };
            let takes_formatting = !only_text
                && cell.is_none()
                && !this.app.read(cx).markdown_mode
                && !this.draft.in_code(this.selection(cx).start);
            let html = html.replace([OBJECT_MARK, TABLE_MARK, CUSTOM_EMOJI_MARK], "");
            let pasted = takes_formatting
                .then(|| Draft::from_pasted_html(&html))
                .flatten()
                .filter(|pasted| this.editing.is_none() || pasted.has_text());
            if let Some(pasted) = pasted {
                this.insert_pasted_html(&pasted, window, cx);
                return;
            }
            let text = Draft::pasted_html_text(&html)
                .replace([OBJECT_MARK, TABLE_MARK, CUSTOM_EMOJI_MARK], "");
            if !text.trim().is_empty() {
                this.pasted_markdown = None;
                cell.unwrap_or_else(|| this.input.clone())
                    .update(cx, |state, cx| state.replace(text, window, cx));
            }
        });
    }

    fn insert_pasted_html(
        &mut self,
        pasted: &PastedHtml,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (cursor, images) = self.draft.insert_pasted(self.selection(cx), pasted);
        self.commit(Some(cursor), window, cx);
        if !images.is_empty() {
            self.paste_step = Some(self.history_index);
        }
        self.add_pasted_sources(images, window, cx);
    }

    /// Each image of a rich paste goes in at its place once fetched, then uploads like a pasted
    /// screenshot, as Teams web uploads every pasted image it does not host itself.
    fn add_pasted_sources(
        &mut self,
        images: Vec<(usize, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing.is_some() || images.is_empty() {
            return;
        }
        self.make_room(images.len(), cx);
        let ids = self
            .tray
            .add_pending(&vec![pasted_image_name(); images.len()]);
        let destination = self.destination(cx);
        let state = self.app.read(cx);
        let engine = state.engine.clone().filter(|_| !state.mode.demo);
        for (id, (offset, source)) in ids.into_iter().zip(images) {
            self.pending_anchors.insert(id, offset);
            let local = data_url_image(&source);
            let fetched = match (&local, &engine) {
                (None, Some(engine)) => {
                    let engine = engine.clone();
                    Some(runtime::spawn(
                        async move { engine.pasted_image(&source).await },
                    ))
                }
                _ => None,
            };
            cx.spawn_in(window, async move |this, cx| {
                let bytes = match (local, fetched) {
                    (Some(bytes), _) => Some(bytes),
                    (None, Some(receiver)) => match receiver.await {
                        Ok(Ok(bytes)) => Some(bytes),
                        Ok(Err(error)) => {
                            app_base::diagnostics::record(format!(
                                "attachments: pasted image failed: {error}"
                            ));
                            None
                        }
                        Err(_) => None,
                    },
                    (None, None) => None,
                };
                let loaded = match bytes {
                    Some(bytes) => {
                        cx.background_executor()
                            .spawn(async move { prepare_fetched_image(bytes, destination) })
                            .await
                    }
                    None => Err(tr_with(
                        "composer.upload.paste_failed",
                        &[("name", &pasted_image_name())],
                    )),
                };
                this.update_in(cx, |this, window, cx| {
                    this.finish_reading(id, loaded, window, cx)
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }

    pub(super) fn finish_reading(
        &mut self,
        id: u64,
        loaded: Result<LoadedFile, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match loaded {
            Ok(loaded) => {
                let destination = self.destination(cx);
                let job = self.tray.finish_reading(id, loaded, destination);
                if self.tray.image(id).is_none() {
                    self.pending_anchors.remove(&id);
                } else if self.editing.is_none() {
                    self.insert_image_token(id, window, cx);
                }
                if let Some(job) = job {
                    self.start_upload(job, cx);
                }
            }
            Err(message) => {
                self.pending_anchors.remove(&id);
                self.tray.fail_reading(id, message);
            }
        }
        cx.notify();
    }
    pub(super) fn start_upload(&mut self, job: UploadJob, cx: &mut Context<Self>) {
        let Some(conversation_id) = self.conversation_id.clone().filter(|id| !id.is_empty()) else {
            self.tray.finish_upload(job.id, refused_file_job(&job));
            return;
        };
        let state = self.app.read(cx);
        if state.mode.read_only
            || !state.shown
            || (!state.mode.demo
                && state.mode.context != state::account_context::TeamsContext::Work)
        {
            self.tray.finish_upload(job.id, refused_file_job(&job));
            return;
        }
        let (demo, engine) = (state.mode.demo, state.engine.clone());
        if demo {
            self.simulate_upload(job, cx);
            return;
        }
        let Some(engine) = engine else {
            self.tray.finish_upload(job.id, refused_file_job(&job));
            return;
        };
        let state = self.app.read(cx);
        if !Arc::ptr_eq(engine.store(), &state.store) {
            self.tray.finish_upload(job.id, refused_file_job(&job));
            self.tray.set_notice(tr("shared_tab.item_changed"));
            cx.notify();
            return;
        }
        let session_guard = match &job.kind {
            JobKind::Share(uploaded) => self
                .attachment_owners
                .iter()
                .find(|proof| proof.matches(uploaded))
                .and_then(|proof| proof.resolve(state))
                .filter(|(owner, _)| Arc::ptr_eq(owner, &engine))
                .map(|(_, epoch)| epoch),
            JobKind::Upload => engine.capture_attachment_workflow_epoch().ok(),
        };
        let account = state.account.name().map(str::to_owned);
        let store = Arc::downgrade(&state.store);
        let Some(session_guard) = session_guard else {
            self.tray.finish_upload(job.id, refused_file_job(&job));
            self.tray.set_notice(tr("shared_tab.item_changed"));
            cx.notify();
            return;
        };
        let ordinary = match engine.begin_ordinary_file_workflow() {
            Ok(leases) => Arc::new(leases),
            Err(error) => {
                self.tray.finish_upload(job.id, refused_file_job(&job));
                self.tray.set_notice(state::notice::short_error(&error));
                cx.notify();
                return;
            }
        };
        let workflow = Arc::new(UploadWorkflow {
            engine: engine.clone(),
            ordinary,
            session: session_guard,
            account,
            store,
        });
        let worker_workflow = workflow.clone();
        let id = job.id;
        let (event_sender, mut event_receiver) =
            tokio::sync::mpsc::unbounded_channel::<UploadEvent>();
        let finished_sender = event_sender.clone();
        let (_, handle) = runtime::spawn_abortable(async move {
            let _ordinary_workflow = worker_workflow;
            let result = async {
                if !_ordinary_workflow.live_session() {
                    return refused_file_job(&job);
                }
                let uploaded = match job.kind {
                    JobKind::Upload => {
                        let progress_sender = event_sender.clone();
                        let uploaded = engine
                            .upload_attachment_file(
                                &conversation_id,
                                &job.name,
                                &job.bytes,
                                move |percent| {
                                    let _ = progress_sender.send(UploadEvent::Progress(percent));
                                },
                            )
                            .await;
                        match uploaded {
                            Ok(uploaded) => {
                                if event_sender
                                    .send(UploadEvent::Uploaded(uploaded.clone()))
                                    .is_err()
                                {
                                    // No receiver can own this upload now. Do
                                    // not continue with a separate sharing write.
                                    return UploadResult::ShareFailed(uploaded);
                                }
                                uploaded
                            }
                            Err(error) => {
                                app_base::diagnostics::record(format!(
                                    "attachments: upload failed: {error}"
                                ));
                                return UploadResult::Failed;
                            }
                        }
                    }
                    JobKind::Share(uploaded) => uploaded,
                };
                let Some(reference) = uploaded.reference() else {
                    return UploadResult::Failed;
                };
                if !_ordinary_workflow.live_session()
                    || !engine.attachment_workflow_epoch_current(
                        &_ordinary_workflow.session,
                        uploaded.home_drive,
                    )
                {
                    return UploadResult::ShareFailed(uploaded);
                }
                let end = match engine.share_attachment(&conversation_id, &uploaded).await {
                    Ok(link) => super::super::attachment_tray::ShareEnd::Linked(link),
                    Err(error) => {
                        app_base::diagnostics::record(format!(
                            "attachments: share failed: {error}"
                        ));
                        if matches!(
                            error,
                            teams_core::Error::Graph(graph::Error::SharingDenied(_))
                        ) {
                            super::super::attachment_tray::ShareEnd::Denied
                        } else {
                            super::super::attachment_tray::ShareEnd::Failed
                        }
                    }
                };
                super::super::attachment_tray::result_of_share(uploaded, reference, end)
            }
            .await;
            if let Err(lost) = finished_sender.send(UploadEvent::Finished(result))
                && Self::event_has_remote(&lost.0)
            {
                app_base::diagnostics::record(
                    "attachments: completed upload event lost; no automatic deletion".to_owned(),
                );
            }
        });
        self.uploads.insert(
            id,
            UploadHandle::Network {
                abort: handle,
                workflow: workflow.clone(),
            },
        );
        cx.spawn(async move |this, cx| {
            while let Some(event) = event_receiver.recv().await {
                let known_remote = Self::event_has_remote(&event);
                let updated = this.update(cx, |this, cx| {
                    this.receive_network_upload_event(id, &workflow, event, cx)
                });
                match updated {
                    Ok((Some(orphan), true, live_owner)) => workflow.discard_known(orphan, live_owner),
                    Ok((_, true, _)) => {}
                    Ok((_, false, _)) => {
                        if known_remote {
                            app_base::diagnostics::record("attachments: upload event belongs to a stale composer context; no automatic deletion".to_owned());
                        }
                    }
                    Err(_) => {
                        if known_remote {
                            // The composer may have persisted the draft. Do
                            // not auto-delete a known upload without proof.
                            app_base::diagnostics::record("attachments: upload event lost after composer disposal; no automatic deletion".to_owned());
                        }
                        break;
                    }
                }
            }
            // If the worker exits without delivering Finished, never let an
            // exact old handle pin the admission lease forever. A retained
            // item in the original account may retry the known share only.
            let _ = this.update(cx, |this, cx| this.end_network_upload(id, &workflow, cx));
        })
        .detach();
    }

    fn exact_network_upload(&self, id: u64, workflow: &Arc<UploadWorkflow>) -> bool {
        matches!(self.uploads.get(&id),
            Some(UploadHandle::Network { workflow: active, .. }) if Arc::ptr_eq(active, workflow))
    }

    fn end_network_upload(
        &mut self,
        id: u64,
        workflow: &Arc<UploadWorkflow>,
        cx: &mut Context<Self>,
    ) {
        if !self.exact_network_upload(id, workflow) {
            return;
        }
        let same_owner = workflow.same_account_store(self.app.read(cx));
        if let Some(handle) = self.uploads.remove(&id) {
            handle.cancel();
        }
        if same_owner {
            let result = self
                .tray
                .uploaded_file(id)
                .map(UploadResult::ShareFailed)
                .unwrap_or(UploadResult::Failed);
            self.tray.finish_upload(id, result);
            cx.notify();
        }
    }

    // Picker identity is deliberately not consulted here. Editing can
    // invalidate a picker while the exact upload and retained tray survive.
    fn receive_network_upload_event(
        &mut self,
        id: u64,
        workflow: &Arc<UploadWorkflow>,
        event: UploadEvent,
        cx: &mut Context<Self>,
    ) -> (Option<UploadedFile>, bool, bool) {
        if !self.exact_network_upload(id, workflow) {
            return (None, false, false);
        }
        let state = self.app.read(cx);
        if !workflow.same_account_store(state)
            || !self.tray.items().iter().any(|item| item.id == id)
        {
            // Remove only this original handle; never mutate a foreign tray.
            if let Some(handle) = self.uploads.remove(&id) {
                handle.cancel();
            }
            return (None, false, false);
        }
        let live_owner = workflow.matches_current_owner(state);
        let orphan = match event {
            UploadEvent::Progress(percent) => {
                self.tray.set_progress(id, percent);
                None
            }
            UploadEvent::Uploaded(uploaded) => self.tray.mark_uploaded(id, uploaded),
            UploadEvent::Finished(result) => self.finish_upload(id, result),
        };
        if let Some(file) = self.tray.uploaded_file(id) {
            self.remember_attachment_owner(&file, workflow);
        }
        cx.notify();
        (orphan, true, live_owner)
    }

    fn event_has_remote(event: &UploadEvent) -> bool {
        match event {
            UploadEvent::Uploaded(_) | UploadEvent::Finished(UploadResult::ShareFailed(_)) => true,
            UploadEvent::Finished(UploadResult::Done(done) | UploadResult::NotShared(done)) => {
                done.uploaded.is_some()
            }
            _ => false,
        }
    }

    pub(super) fn simulate_upload(&mut self, job: UploadJob, cx: &mut Context<Self>) {
        let id = job.id;
        let fails = job.name.to_lowercase().contains("fail") && self.demo_failed.insert(id);
        let task = cx.spawn(async move |this, cx| {
            for step in 1..=DEMO_UPLOAD_STEPS {
                cx.background_executor().timer(DEMO_UPLOAD_STEP).await;
                if fails && step == DEMO_FAILURE_STEP {
                    this.update(cx, |this, cx| {
                        this.finish_upload_in_demo(id, UploadResult::Failed, cx)
                    })
                    .ok();
                    return;
                }
                let percent = (u32::from(step) * 100 / u32::from(DEMO_UPLOAD_STEPS)) as u8;
                this.update(cx, |this, cx| this.set_progress(id, percent, cx))
                    .ok();
            }
            let reference = FileReference {
                attachment_id: format!("demo-attachment-{id}"),
                content_url: format!("https://demo.invalid/files/{}", job.name),
                name: job.name,
            };
            let done = DoneFile {
                reference,
                uploaded: None,
            };
            this.update(cx, |this, cx| {
                this.finish_upload_in_demo(id, UploadResult::Done(done), cx)
            })
            .ok();
        });
        self.uploads.insert(id, UploadHandle::Demo(task));
    }
    pub(super) fn set_progress(&mut self, id: u64, percent: u8, cx: &mut Context<Self>) {
        self.tray.set_progress(id, percent);
        cx.notify();
    }
    pub(super) fn finish_upload(&mut self, id: u64, result: UploadResult) -> Option<UploadedFile> {
        self.uploads.remove(&id);
        self.tray.finish_upload(id, result)
    }
    pub(super) fn finish_upload_in_demo(
        &mut self,
        id: u64,
        result: UploadResult,
        cx: &mut Context<Self>,
    ) {
        self.finish_upload(id, result);
        cx.notify();
    }
    pub(super) fn remove_attachment(&mut self, id: u64, _: &mut Window, cx: &mut Context<Self>) {
        let owner = self.uploads.remove(&id).and_then(UploadHandle::cancel);
        let uploaded = self.tray.remove(id);
        if let (Some(file), Some(owner)) = (uploaded.as_ref(), owner) {
            self.discard_uploaded_with_owners(vec![file.clone()], vec![(file.clone(), owner)], cx);
        } else {
            self.discard_uploaded(uploaded.into_iter().collect(), cx);
        }
        self.schedule_draft_save(cx);
        cx.notify();
    }
    pub(super) fn retry_attachment(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.files_refused(cx) {
            self.remove_attachment(id, window, cx);
            self.tray.set_notice(tr(super::attach_menu::FILES_EXTERNAL));
        } else if let Some(job) = self.tray.retry(id) {
            self.start_upload(job, cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod admission_tests {
    use super::{
        AppState, AttachmentOwnerProof, Composer, Destination, DoneFile, EditPreview, JobKind,
        LoadedFile, UploadEvent, UploadHandle, UploadJob, UploadResult, UploadWorkflow,
        UploadedFile, refused_file_job, runtime,
    };
    use gpui_kit::{AppContext as _, Context, TestAppContext, WindowOptions};
    use std::sync::Arc;
    struct NoAttachmentNetwork;
    impl session::Transport for NoAttachmentNetwork {
        fn check(&self) -> session::BoxFuture<'_, session::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn open(
            &self,
            _: session::App,
            _: bool,
        ) -> session::BoxFuture<'_, session::Result<Option<session::OpenedTab>>> {
            panic!("attachment owner proof must not open a tab")
        }
        fn wake(&self, _: session::App) -> session::BoxFuture<'_, session::Result<()>> {
            panic!("attachment owner proof must not wake a tab")
        }
        fn diagnose(
            &self,
            _: &'static [session::App],
        ) -> session::BoxFuture<'_, session::Result<session::Diagnosis>> {
            panic!("attachment owner proof must not diagnose a tab")
        }
    }

    #[tokio::test]
    async fn completed_attachment_cleanup_uses_verified_original_owner_not_foreign_store() {
        let session = session::Session::with_transport(
            Arc::new(NoAttachmentNetwork),
            session::SessionConfig::default(),
        )
        .await
        .unwrap();
        let original_store = Arc::new(store::Store::open_in_memory().unwrap());
        let foreign_store = Arc::new(store::Store::open_in_memory().unwrap());
        let owner = Arc::new(crate::backend::Engine::new(
            graph::Graph::new(session.clone()),
            original_store.clone(),
        ));
        let foreign = Arc::new(crate::backend::Engine::new(
            graph::Graph::new(session.clone()),
            foreign_store.clone(),
        ));
        let mut state = AppState::new(original_store.clone(), state::app_state::Mode::default());
        let proof = AttachmentOwnerProof {
            drive_id: "drive".into(),
            item_id: "item".into(),
            e_tag: "v1".into(),
            home_drive: false,
            account: state.account.name().map(str::to_owned),
            store: Arc::downgrade(&original_store),
            engine: Some(Arc::downgrade(&owner)),
            session: Some(owner.capture_attachment_workflow_epoch().unwrap()),
        };
        state.engine = Some(owner.clone());
        assert!(Arc::ptr_eq(&proof.resolve(&state).unwrap().0, &owner));
        state.shown = false;
        assert!(proof.resolve(&state).is_none());
        state.shown = true;
        state.mode.read_only = true;
        assert!(proof.resolve(&state).is_none());
        state.mode.read_only = false;
        state.store = foreign_store;
        state.engine = Some(foreign.clone());
        assert!(proof.resolve(&state).is_none());
        owner.remote().session().end_token_cooldowns();
        assert!(proof.resolve(&state).is_none());
        state.store = original_store.clone();
        state.engine = Some(owner.clone());
        assert!(proof.resolve(&state).is_none());
        state.engine = Some(foreign.clone());
        drop(owner);
        assert!(proof.resolve(&state).is_none());
        let reconnect = Arc::new(crate::backend::Engine::new(
            graph::Graph::new(session),
            original_store.clone(),
        ));
        state.store = original_store;
        state.engine = Some(reconnect.clone());
        assert!(Arc::ptr_eq(&proof.resolve(&state).unwrap().0, &reconnect));
        state.account = store::account::Account::named("other-owner").unwrap();
        assert!(proof.resolve(&state).is_none());
    }

    fn uploaded_fixture() -> UploadedFile {
        UploadedFile {
            drive_id: "drive".into(),
            item_id: "item".into(),
            name: "file.txt".into(),
            web_url: "https://contoso.sharepoint.com/sites/demo/file.txt".into(),
            web_dav_url: None,
            etag: "\"{4F2A9C1E-0B7D-4C3A-9E55-1A2B3C4D5E6F},1\"".into(),
            home_drive: false,
        }
    }

    #[tokio::test]
    async fn home_attachment_authority_checks_the_actual_home_cleanup_session() {
        let home =
            session::Session::with_transport(Arc::new(NoAttachmentNetwork), Default::default())
                .await
                .unwrap();
        let guest =
            session::Session::with_transport(Arc::new(NoAttachmentNetwork), Default::default())
                .await
                .unwrap();
        let unrelated =
            session::Session::with_transport(Arc::new(NoAttachmentNetwork), Default::default())
                .await
                .unwrap();
        let home_store = Arc::new(store::Store::open_in_memory().unwrap());
        let guest_store = Arc::new(store::Store::open_in_memory().unwrap());
        let owner = Arc::new(crate::backend::Engine::new(
            graph::Graph::new(home.clone()),
            home_store.clone(),
        ));
        let guest_engine = crate::backend::Engine::new(
            graph::Graph::new(guest.clone()).with_home_drive(home.clone()),
            guest_store.clone(),
        )
        .with_home_engine(owner);
        let epoch = guest_engine.capture_attachment_workflow_epoch().unwrap();
        assert!(guest_engine.attachment_workflow_epoch_current(&epoch, true));
        home.end_token_cooldowns();
        assert!(!guest_engine.attachment_workflow_epoch_current(&epoch, true));
        let mut item = uploaded_fixture();
        item.home_drive = true;
        assert!(
            guest_engine
                .discard_attachment_with_epoch(&item, &epoch)
                .await
                .is_err()
        );
        assert!(home_store.pending_discards().unwrap().is_empty());
        let foreign = Arc::new(crate::backend::Engine::new(
            graph::Graph::new(unrelated),
            home_store,
        ));
        let mismatched = crate::backend::Engine::new(
            graph::Graph::new(guest).with_home_drive(home),
            guest_store,
        )
        .with_home_engine(foreign);
        assert!(mismatched.capture_attachment_workflow_epoch().is_err());
    }

    #[gpui_kit::test]
    fn active_attachment_survives_edit_and_stale_owner_releases_only_original_handle(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let session = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(session::Session::with_transport(
                Arc::new(NoAttachmentNetwork),
                Default::default(),
            ))
            .unwrap();
        let store = Arc::new(store::Store::open_in_memory().unwrap());
        let engine = Arc::new(crate::backend::Engine::new(
            graph::Graph::new(session),
            store.clone(),
        ));
        let (window_handle, composer) = cx.update(|cx| {
            let app = cx.new(|_| {
                let mut state = AppState::new(store.clone(), state::app_state::Mode::default());
                state.engine = Some(engine.clone());
                state
            });
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Composer::new(app, window, cx))
            })
            .unwrap()
        });
        cx.update_window(window_handle, |_, window, cx| {
            composer.update(cx, |composer, cx| {
                composer.set_conversation("chat-a", window, cx);
                let attach = |composer: &mut Composer, name: &str, cx: &mut Context<Composer>| {
                    let id = composer.tray.add_pending(&[name.to_owned()])[0];
                    assert!(
                        composer
                            .tray
                            .finish_reading(id, LoadedFile::new(b"abc".to_vec()), Destination::Chat)
                            .is_some()
                    );
                    let workflow = Arc::new(UploadWorkflow {
                        engine: engine.clone(),
                        ordinary: Arc::new(engine.begin_ordinary_file_workflow().unwrap()),
                        session: engine.capture_attachment_workflow_epoch().unwrap(),
                        account: composer.app.read(cx).account.name().map(str::to_owned),
                        store: Arc::downgrade(&store),
                    });
                    let (_, abort) = runtime::spawn_abortable(async {});
                    composer.uploads.insert(
                        id,
                        UploadHandle::Network {
                            abort,
                            workflow: workflow.clone(),
                        },
                    );
                    (id, workflow)
                };
                let (id, workflow) = attach(composer, "file.txt", cx);
                let picker = composer.attachment_picker_identity.clone();
                let mut draft = composer.compose(cx);
                draft.edit = Some(EditPreview {
                    message_id: "m1".into(),
                    excerpt: "old".into(),
                    scheduled: None,
                    post: false,
                });
                composer.begin_edit(draft, window, cx);
                assert!(!Arc::ptr_eq(&picker, &composer.attachment_picker_identity));
                assert!(composer.exact_network_upload(id, &workflow));
                let file = uploaded_fixture();
                assert!(
                    composer
                        .receive_network_upload_event(
                            id,
                            &workflow,
                            UploadEvent::Uploaded(file.clone()),
                            cx
                        )
                        .1
                );
                let result = UploadResult::Done(DoneFile {
                    reference: file.reference().unwrap(),
                    uploaded: Some(file.clone()),
                });
                assert!(
                    composer
                        .receive_network_upload_event(
                            id,
                            &workflow,
                            UploadEvent::Finished(result),
                            cx
                        )
                        .1
                );
                assert!(!composer.exact_network_upload(id, &workflow));
                assert_eq!(Arc::strong_count(&workflow), 1);
                assert_eq!(composer.tray.uploaded_file(id), Some(file.clone()));
                composer.cancel_edit(window, cx);
                let (stale_id, stale) = attach(composer, "other.txt", cx);
                let app = composer.app.clone();
                app.update(cx, |state, _| {
                    state.store = Arc::new(store::Store::open_in_memory().unwrap())
                });
                assert!(
                    !composer
                        .receive_network_upload_event(
                            stale_id,
                            &stale,
                            UploadEvent::Uploaded(file),
                            cx
                        )
                        .1
                );
                assert!(!composer.exact_network_upload(stale_id, &stale));
                assert_eq!(Arc::strong_count(&stale), 1);
                assert!(composer.tray.uploaded_file(stale_id).is_none());
                assert_eq!(composer.tray.items().len(), 2);
            });
        })
        .unwrap();
    }

    #[test]
    fn refusing_a_share_job_keeps_the_existing_uploaded_identity() {
        let uploaded = UploadedFile {
            drive_id: "drive".into(),
            item_id: "item".into(),
            name: "file.txt".into(),
            web_url: "https://contoso.sharepoint.com/sites/demo/file.txt".into(),
            web_dav_url: None,
            etag: "v1".into(),
            home_drive: false,
        };
        let job = UploadJob {
            id: 1,
            name: "file.txt".into(),
            bytes: Arc::new(vec![1]),
            kind: JobKind::Share(uploaded.clone()),
        };
        assert!(
            matches!(refused_file_job(&job), UploadResult::ShareFailed(actual) if actual == uploaded)
        );
        let upload = UploadJob {
            kind: JobKind::Upload,
            ..job
        };
        assert!(matches!(refused_file_job(&upload), UploadResult::Failed));
    }
}
