use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use super::*;

const MAX_TREE_ENTRIES: usize = 10_000;
const MAX_TREE_DEPTH: usize = 64;

#[derive(Clone, Debug)]
pub(super) enum UploadTask {
    Folder {
        path: PathBuf,
        relative: PathBuf,
        root: PathBuf,
    },
    File {
        path: PathBuf,
        parent: PathBuf,
        root: Option<PathBuf>,
    },
}

pub(super) fn regular_local_path(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if metadata.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Directory junctions and other reparse points are not ordinary selected directories.
        if metadata.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    metadata.is_file() || metadata.is_dir()
}

pub(super) fn safe_upload_file(path: &Path, root: Option<&Path>) -> bool {
    if !regular_local_path(path) {
        return false;
    }
    let Some(root) = root else {
        return true;
    };
    if !path.starts_with(root) {
        return false;
    }
    path.ancestors()
        .take_while(|ancestor| ancestor.starts_with(root))
        .all(regular_local_path)
}

/// Parent tasks precede their children. Never walk links/junctions, including an explicitly
/// selected root. A skipped item is counted, and an unreadable root produces no writes.
pub(super) fn scan_upload_tree(
    root: &Path,
) -> Result<(VecDeque<UploadTask>, usize, Vec<String>), ()> {
    let Some(name) = root.file_name() else {
        return Err(());
    };
    if !regular_local_path(root) || !root.is_dir() {
        return Err(());
    }
    let mut tasks = VecDeque::new();
    let mut stack = vec![(root.to_path_buf(), PathBuf::from(name), 0)];
    let mut skipped = 0;
    let mut details = Vec::new();
    while let Some((path, relative, depth)) = stack.pop() {
        if tasks.len() + skipped >= MAX_TREE_ENTRIES {
            return Err(());
        }
        if depth > MAX_TREE_DEPTH || !safe_upload_file(&path, Some(root)) {
            skipped += 1;
            if details.len() < 5 {
                details.push(relative.display().to_string());
            }
            continue;
        }
        if path.is_dir() {
            let Ok(entries) = std::fs::read_dir(&path) else {
                if depth == 0 {
                    return Err(());
                }
                skipped += 1;
                if details.len() < 5 {
                    details.push(relative.display().to_string());
                }
                continue;
            };
            let mut children = Vec::new();
            for entry in entries {
                match entry {
                    Ok(entry) => children.push(entry.path()),
                    Err(_) => skipped += 1,
                }
                if tasks.len() + stack.len() + children.len() + skipped >= MAX_TREE_ENTRIES {
                    return Err(());
                }
            }
            tasks.push_back(UploadTask::Folder {
                path: path.clone(),
                relative: relative.clone(),
                root: root.to_path_buf(),
            });
            children.sort();
            for child in children.into_iter().rev() {
                let child_relative = relative.join(child.file_name().ok_or(())?);
                stack.push((child, child_relative, depth + 1));
            }
        } else {
            let parent = relative.parent().ok_or(())?.to_path_buf();
            tasks.push_back(UploadTask::File {
                path,
                parent,
                root: Some(root.to_path_buf()),
            });
        }
    }
    Ok((tasks, skipped, details))
}

/// A drop can contain both files and directories. Use the same recursive planner as
/// the folder chooser before starting any upload; a directory is never a File task.
pub(super) fn scan_upload_paths(
    paths: &[PathBuf],
) -> Result<(VecDeque<UploadTask>, usize, Vec<String>), &'static str> {
    if paths.len() > MAX_TREE_ENTRIES {
        return Err("entry-limit");
    }
    let mut tasks = VecDeque::new();
    let mut skipped = 0;
    let mut details = Vec::new();
    let mut folder_names = BTreeSet::new();
    for path in paths {
        if tasks.len() + skipped >= MAX_TREE_ENTRIES {
            return Err("entry-limit");
        }
        if !regular_local_path(path) {
            skipped += 1;
            if details.len() < 5 {
                details.push(display_name(path));
            }
        } else if path.is_dir() {
            // Different selected roots must not share a remote parent-map key.
            let name = path.file_name().ok_or("invalid-folder-root")?;
            if !folder_names.insert(name.to_string_lossy().to_lowercase()) {
                return Err("duplicate-folder-root");
            }
            let (mut tree, tree_skipped, tree_details) =
                scan_upload_tree(path).map_err(|_| "tree-unreadable-or-limit")?;
            if tasks.len() + skipped + tree.len() + tree_skipped > MAX_TREE_ENTRIES {
                return Err("entry-limit");
            }
            tasks.append(&mut tree);
            skipped += tree_skipped;
            let remaining_details = 5usize.saturating_sub(details.len());
            details.extend(tree_details.into_iter().take(remaining_details));
        } else {
            tasks.push_back(UploadTask::File {
                path: path.clone(),
                parent: PathBuf::new(),
                root: None,
            });
        }
    }
    Ok((tasks, skipped, details))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::safe_upload_file;
    use super::{MAX_TREE_ENTRIES, UploadTask, scan_upload_paths, scan_upload_tree};
    #[cfg(unix)]
    #[test]
    fn upload_scan_and_download_path_check_do_not_follow_links() {
        let path = std::env::temp_dir().join(format!(
            "rusty-library-link-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let root = path.join("root");
        let outside = path.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(outside.join("nested")).unwrap();
        std::fs::write(outside.join("nested/file.txt"), b"demo").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let (tasks, skipped, details) = scan_upload_tree(&root).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(skipped, 1);
        assert_eq!(details.len(), 1);
        assert!(!safe_upload_file(
            &root.join("link/nested/file.txt"),
            Some(&root)
        ));
        assert!(!safe_upload_file(&root.join("link/nested"), Some(&root)));
        let (tasks, skipped, _) = scan_upload_paths(&[root.join("link")]).unwrap();
        assert!(tasks.is_empty());
        assert_eq!(skipped, 1);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn dropped_paths_plan_files_and_folders_before_upload() {
        let path = std::env::temp_dir().join(format!(
            "rusty-library-drop-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let folder = path.join("folder");
        let file = path.join("standalone.txt");
        std::fs::create_dir_all(folder.join("nested/empty")).unwrap();
        std::fs::write(folder.join("nested/file.txt"), b"demo").unwrap();
        std::fs::write(&file, b"demo").unwrap();
        let missing = path.join("missing");
        let (tasks, skipped, details) =
            scan_upload_paths(&[file.clone(), folder.clone(), missing]).unwrap();
        assert_eq!(tasks.len(), 5);
        assert_eq!(skipped, 1);
        assert_eq!(details.len(), 1);
        assert!(matches!(
            tasks.front(),
            Some(UploadTask::File { path, parent, root: None })
                if path == &file && parent.as_os_str().is_empty()
        ));
        assert!(matches!(
            tasks.get(1),
            Some(UploadTask::Folder { path, relative, root })
                if path == &folder && relative.ends_with("folder") && root == &folder
        ));
        assert!(tasks.iter().any(|task| matches!(
            task,
            UploadTask::File { parent, root: Some(root), .. }
                if parent.ends_with("folder/nested") && root == &folder
        )));
        assert!(tasks.iter().any(|task| matches!(
            task,
            UploadTask::Folder { relative, .. } if relative.ends_with("nested/empty")
        )));
        assert!(!tasks.iter().any(|task| matches!(
            task, UploadTask::File { path, .. } if path == &folder
        )));
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn dropped_paths_reject_ambiguous_folder_roots() {
        let path = std::env::temp_dir().join(format!(
            "rusty-library-drop-duplicates-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let first = path.join("first/folder");
        let second = path.join("second/Folder");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        assert!(matches!(
            scan_upload_paths(&[first, second]),
            Err("duplicate-folder-root")
        ));
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn dropped_paths_reject_oversized_selections_before_scanning() {
        let paths = vec![std::path::PathBuf::new(); MAX_TREE_ENTRIES + 1];
        assert!(matches!(scan_upload_paths(&paths), Err("entry-limit")));
    }

    #[test]
    fn tree_scan_preserves_empty_and_nested_folders() {
        let path = std::env::temp_dir().join(format!(
            "rusty-library-tree-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(path.join("nested/empty")).unwrap();
        std::fs::write(path.join("nested/file.txt"), b"demo").unwrap();
        let (tasks, skipped, details) = scan_upload_tree(&path).unwrap();
        assert_eq!(skipped, 0);
        assert!(details.is_empty());
        assert_eq!(tasks.len(), 4);
        assert!(matches!(tasks.front(), Some(UploadTask::Folder { .. })));
        assert!(tasks.iter().any(|task| matches!(task, UploadTask::Folder {relative, ..} if relative.ends_with("nested/empty"))));
        assert!(tasks.iter().any(
            |task| matches!(task, UploadTask::File {parent, ..} if parent.ends_with("nested"))
        ));
        std::fs::remove_dir_all(&path).unwrap();
    }
}

use crate::views::shared_tab::DestinationView;
use std::sync::atomic::{AtomicBool, Ordering};
use teams_core::{LibraryTransfer, QuickSite};

pub(super) struct TransferPicker {
    token: Arc<()>,
    revision: u64,
    action: LibraryTransfer,
    allow_sites: bool,
    source: DriveFolder,
    entries: Vec<DriveEntry>,
    path: LibraryPath,
    folders: Vec<DriveEntry>,
    sites: Vec<QuickSite>,
    loading: bool,
    failed: bool,
}

impl TransferPicker {
    pub(super) fn view(&self) -> DestinationView<'_> {
        DestinationView {
            action: self.action,
            allow_sites: self.allow_sites,
            path: &self.path,
            folders: &self.folders,
            sites: &self.sites,
            revision: self.revision,
            count: self.entries.len(),
            loading: self.loading,
            failed: self.failed,
            can_confirm: self.path.current() != &self.source
                && !self.loading
                && !self.failed
                && !self
                    .entries
                    .iter()
                    .any(|entry| entry.folder() == *self.path.current())
                && (self.action == LibraryTransfer::Copy
                    || self.path.current().drive_id == self.source.drive_id),
        }
    }
}

pub(super) struct AdvancedOperation {
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) status: String,
    pub(super) percent: Option<u8>,
}

impl ConversationView {
    pub(super) fn begin_transfer(
        &mut self,
        entries: Vec<DriveEntry>,
        action: LibraryTransfer,
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty()
            || self.shared.upload_busy()
            || self.shared.mutation_running
            || self.shared.transfer_picker.is_some()
        {
            return;
        }
        let Some(path) = self.shared.path.as_ref() else {
            return;
        };
        let source = path.current().clone();
        let root = path.crumbs()[0].clone();
        let token = Arc::new(());
        self.close_new_folder(cx);
        self.shared.pending_delete.clear();
        let allow_sites = action == LibraryTransfer::Copy && !self.app.read(cx).mode.demo;
        self.shared.transfer_revision = self.shared.transfer_revision.wrapping_add(1);
        self.shared.transfer_picker = Some(TransferPicker {
            token: token.clone(),
            revision: self.shared.transfer_revision,
            action,
            allow_sites,
            source,
            entries,
            path: LibraryPath::new(root),
            folders: Vec::new(),
            sites: Vec::new(),
            loading: true,
            failed: false,
        });
        self.load_destination(cx);
        let state = self.app.read(cx);
        if state.mode.demo || action != LibraryTransfer::Copy {
            return;
        }
        let Some(engine) = state.engine.clone() else {
            return;
        };
        let receiver = runtime::spawn(async move { engine.picker_sites().await });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(sites)) = receiver.await {
                this.update(cx, |this, cx| {
                    let Some(picker) = this.shared.transfer_picker.as_mut() else {
                        return;
                    };
                    if Arc::ptr_eq(&picker.token, &token) {
                        picker.sites = sites;
                        cx.notify();
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    fn load_destination(&mut self, cx: &mut Context<Self>) {
        let Some(picker) = self.shared.transfer_picker.as_mut() else {
            return;
        };
        self.shared.transfer_revision = self.shared.transfer_revision.wrapping_add(1);
        picker.revision = self.shared.transfer_revision;
        let revision = picker.revision;
        let token = picker.token.clone();
        let folder = picker.path.current().clone();
        picker.folders.clear();
        picker.loading = true;
        picker.failed = false;
        let state = self.app.read(cx);
        let (demo, engine) = (state.mode.demo, state.engine.clone());
        if demo {
            picker.folders = sorted_entries(
                self.demo_library
                    .children(&folder.item_id)
                    .into_iter()
                    .filter(|entry| {
                        entry.is_folder()
                            && !picker.entries.iter().any(|source| {
                                source.id == entry.id && source.drive_id == entry.drive_id
                            })
                    })
                    .collect(),
            );
            picker.loading = false;
            cx.notify();
            return;
        }
        let Some(engine) = engine else {
            picker.loading = false;
            picker.failed = true;
            cx.notify();
            return;
        };
        let receiver = runtime::spawn(async move { engine.library_children(&folder).await });
        cx.spawn(async move |this, cx| {
            let result = receiver.await;
            this.update(cx, |this, cx| {
                let Some(picker) = this.shared.transfer_picker.as_mut() else {
                    return;
                };
                if !Arc::ptr_eq(&picker.token, &token) || picker.revision != revision {
                    return;
                }
                picker.loading = false;
                match result {
                    Ok(Ok(entries)) => {
                        picker.folders = sorted_entries(
                            entries
                                .into_iter()
                                .filter(|entry| {
                                    entry.is_folder()
                                        && !picker.entries.iter().any(|source| {
                                            source.id == entry.id
                                                && source.drive_id == entry.drive_id
                                        })
                                })
                                .collect(),
                        )
                    }
                    Ok(Err(error)) => {
                        log::info!(
                            "library action=destination-list result={}",
                            library_error_status(&error)
                        );
                        picker.failed = true;
                    }
                    Err(_) => picker.failed = true,
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn destination_folder(
        &mut self,
        index: usize,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = self.shared.transfer_picker.as_mut() else {
            return;
        };
        if picker.revision != revision || picker.loading {
            return;
        }
        let Some(folder) = picker.folders.get(index) else {
            return;
        };
        // Do not make the selected folder or its descendants available as a destination.
        if picker
            .entries
            .iter()
            .any(|entry| entry.id == folder.id && entry.drive_id == folder.drive_id)
        {
            return;
        }
        picker.path.enter(folder);
        self.load_destination(cx);
    }

    pub(super) fn destination_crumb(
        &mut self,
        index: usize,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = self.shared.transfer_picker.as_mut() else {
            return;
        };
        if picker.revision != revision || index >= picker.path.crumbs().len() {
            return;
        }
        picker.path.go_to(index);
        self.load_destination(cx);
    }

    pub(super) fn destination_channel(&mut self, revision: u64, cx: &mut Context<Self>) {
        let Some(root) = self
            .shared
            .path
            .as_ref()
            .map(|path| path.crumbs()[0].clone())
        else {
            return;
        };
        let Some(picker) = self.shared.transfer_picker.as_mut() else {
            return;
        };
        if picker.revision != revision {
            return;
        }
        picker.path = LibraryPath::new(root);
        self.load_destination(cx);
    }

    pub(super) fn destination_site(
        &mut self,
        index: Option<usize>,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = self.shared.transfer_picker.as_mut() else {
            return;
        };
        if picker.action != LibraryTransfer::Copy || picker.revision != revision {
            return;
        }
        let (site_id, name) = match index {
            Some(index) => {
                let Some(site) = picker.sites.get(index) else {
                    return;
                };
                (Some(site.id.clone()), site.name.clone())
            }
            None => (None, tr("shared_tab.destination_onedrive")),
        };
        let Some(engine) = self.app.read(cx).engine.clone() else {
            return;
        };
        self.shared.transfer_revision = self.shared.transfer_revision.wrapping_add(1);
        picker.revision = self.shared.transfer_revision;
        let revision = picker.revision;
        let token = picker.token.clone();
        picker.loading = true;
        picker.failed = false;
        picker.folders.clear();
        let receiver = runtime::spawn(async move {
            let root = engine.picker_root(site_id.as_deref()).await?;
            engine.library_destination(&root).await
        });
        cx.spawn(async move |this, cx| {
            let result = receiver.await;
            this.update(cx, |this, cx| {
                let Some(picker) = this.shared.transfer_picker.as_mut() else {
                    return;
                };
                if !Arc::ptr_eq(&picker.token, &token) || picker.revision != revision {
                    return;
                }
                match result {
                    Ok(Ok(folder)) => {
                        picker.path = LibraryPath::new(Crumb {
                            name,
                            folder,
                            web_url: String::new(),
                        });
                        this.load_destination(cx);
                    }
                    Ok(Err(error)) => {
                        log::info!(
                            "library action=destination-root result={}",
                            library_error_status(&error)
                        );
                        picker.loading = false;
                        picker.failed = true;
                        cx.notify();
                    }
                    Err(_) => {
                        picker.loading = false;
                        picker.failed = true;
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn confirm_transfer(&mut self, revision: u64, cx: &mut Context<Self>) {
        let Some(picker) = self.shared.transfer_picker.as_ref() else {
            return;
        };
        if picker.revision != revision
            || !picker.view().can_confirm
            || self.app.read(cx).mode.read_only
        {
            return;
        }
        let picker = self.shared.transfer_picker.take().unwrap();
        let destination = picker.path.current().clone();
        let source = picker.source;
        let action = picker.action;
        let entries = picker.entries;
        let total = entries.len();
        let state = self.app.read(cx);
        let (demo, engine) = (state.mode.demo, state.engine.clone());
        if demo {
            let failed = entries
                .iter()
                .filter(|entry| {
                    !self.demo_library.transfer_item(
                        &source.item_id,
                        &entry.id,
                        &destination.item_id,
                        action,
                    )
                })
                .count();
            self.notice = Some(tr_with(
                "shared_tab.transfer_result",
                &[
                    ("done", &(total - failed).to_string()),
                    ("failed", &failed.to_string()),
                ],
            ));
            self.load_library(cx);
            return;
        }
        let Some(engine) = engine else {
            return;
        };
        let cancelled = self.start_advanced(tr("shared_tab.transfer_progress"), cx);
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.watch_advanced(cancelled.clone(), receiver, cx);
        let running = cancelled.clone();
        let operation = match action {
            LibraryTransfer::Move => "move",
            LibraryTransfer::Copy => "copy",
        };
        let receiver = runtime::spawn(async move {
            let mut done = 0;
            let mut failed = 0;
            let mut details = Vec::new();
            for entry in entries {
                if running.load(Ordering::Relaxed) {
                    break;
                }
                let started = Instant::now();
                match engine
                    .transfer_library_item(&source, &entry, &destination, action)
                    .await
                {
                    Ok(()) => {
                        done += 1;
                        log::info!(
                            "library action={operation} result=ok elapsed_ms={}",
                            started.elapsed().as_millis()
                        );
                    }
                    Err(error) => {
                        failed += 1;
                        if details.len() < 5 {
                            details.push(format!("{}: {}", entry.name, short_error(&error)));
                        }
                        log::info!(
                            "library action={operation} result={} elapsed_ms={}",
                            library_error_status(&error),
                            started.elapsed().as_millis()
                        );
                    }
                }
                let percent = ((done + failed) * 100 / total) as u8;
                let _ = sender.send((
                    tr_with(
                        "shared_tab.transfer_result",
                        &[("done", &done.to_string()), ("failed", &failed.to_string())],
                    ),
                    Some(percent),
                ));
            }
            log::info!(
                "library action={operation} result=finished done={done} failed={failed} remaining={}",
                total - done - failed
            );
            (done, failed, details)
        });
        cx.spawn(async move |this, cx| {
            let outcome = receiver.await;
            this.update(cx, |this, cx| {
                if !this.complete_advanced(&cancelled) {
                    return;
                }
                this.notice = Some(match outcome {
                    Ok((done, failed, details)) => {
                        let label = tr_with(
                            "shared_tab.transfer_result",
                            &[("done", &done.to_string()), ("failed", &failed.to_string())],
                        );
                        if details.is_empty() {
                            label
                        } else {
                            format!("{label} — {}", details.join(" · "))
                        }
                    }
                    Err(_) => tr("shared_tab.change_failed"),
                });
                this.load_library(cx);
            })
            .ok();
        })
        .detach();
    }

    fn start_advanced(&mut self, status: String, cx: &mut Context<Self>) -> Arc<AtomicBool> {
        let cancelled = Arc::new(AtomicBool::new(false));
        self.shared.mutation_running = true;
        self.shared.advanced_operation = Some(AdvancedOperation {
            cancelled: cancelled.clone(),
            status,
            percent: None,
        });
        cx.notify();
        cancelled
    }

    fn watch_advanced(
        &self,
        cancelled: Arc<AtomicBool>,
        mut receiver: tokio::sync::mpsc::UnboundedReceiver<(String, Option<u8>)>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            while let Some((status, percent)) = receiver.recv().await {
                let active = this
                    .update(cx, |this, cx| {
                        let Some(operation) = this.shared.advanced_operation.as_mut() else {
                            return false;
                        };
                        if !Arc::ptr_eq(&operation.cancelled, &cancelled) {
                            return false;
                        }
                        operation.status = status;
                        operation.percent = percent;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !active {
                    break;
                }
            }
        })
        .detach();
    }

    fn complete_advanced(&mut self, cancelled: &Arc<AtomicBool>) -> bool {
        if !self
            .shared
            .advanced_operation
            .as_ref()
            .is_some_and(|op| Arc::ptr_eq(&op.cancelled, cancelled))
        {
            return false;
        }
        self.shared.advanced_operation = None;
        self.shared.mutation_running = false;
        true
    }
}

#[derive(Default)]
struct BulkReport {
    done: usize,
    failed: usize,
    failures: Vec<String>,
}

impl BulkReport {
    fn fail(&mut self, entry: &DriveEntry) {
        self.failed += 1;
        if self.failures.len() < 5 {
            self.failures.push(entry.name.clone());
        }
    }

    fn label(&self) -> String {
        let label = tr_with(
            "shared_tab.download_result",
            &[
                ("done", &self.done.to_string()),
                ("failed", &self.failed.to_string()),
            ],
        );
        if self.failures.is_empty() {
            label
        } else {
            format!("{label} — {}", self.failures.join(" · "))
        }
    }
}

/// Claim a fresh subdirectory atomically. Never reuse an existing local folder or follow a
/// pre-existing junction with the requested name. Graph names are only leaf components.
fn fresh_directory(parent: &Path, name: &str) -> std::io::Result<PathBuf> {
    let name = crate::downloads::safe_file_name(name);
    for number in 0..MAX_TREE_ENTRIES {
        let path = parent.join(crate::downloads::numbered_name(&name, number));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other("no free directory name"))
}

async fn download_tree(
    entries: Vec<DriveEntry>,
    destination: PathBuf,
    engine: Option<Arc<crate::backend::Engine>>,
    demo: Option<crate::demo_library::DemoLibrary>,
    cancelled: Arc<AtomicBool>,
    progress: tokio::sync::mpsc::UnboundedSender<(String, Option<u8>)>,
) -> Result<BulkReport, ()> {
    if !regular_local_path(&destination)
        || !destination.is_dir()
        || cancelled.load(Ordering::Relaxed)
    {
        return Err(());
    }
    let root = fresh_directory(&destination, "Rusty Teams files").map_err(|_| ())?;
    let mut report = BulkReport::default();
    let mut visited = BTreeSet::new();
    let mut stack: Vec<_> = entries
        .into_iter()
        .rev()
        .map(|entry| (entry, root.clone(), 0usize))
        .collect();
    let mut examined = 0;
    while let Some((entry, directory, depth)) = stack.pop() {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        examined += 1;
        if examined > MAX_TREE_ENTRIES
            || depth > MAX_TREE_DEPTH
            || !safe_upload_file(&directory, Some(&destination))
        {
            report.fail(&entry);
            if examined > MAX_TREE_ENTRIES {
                report.failed += stack.len();
                break;
            }
            continue;
        }
        if !visited.insert((entry.drive_id.clone(), entry.id.clone())) {
            report.fail(&entry);
            continue;
        }
        if entry.is_folder() {
            let children = if let Some(demo) = &demo {
                Some(demo.children(&entry.id))
            } else if let Some(engine) = &engine {
                match engine.library_children(&entry.folder()).await {
                    Ok(children) => Some(children),
                    Err(error) => {
                        log::info!(
                            "library action=download phase=list result={}",
                            library_error_status(&error)
                        );
                        None
                    }
                }
            } else {
                None
            };
            let Some(children) = children else {
                report.fail(&entry);
                continue;
            };
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            if !safe_upload_file(&directory, Some(&destination)) {
                report.fail(&entry);
                continue;
            }
            if examined + stack.len() + children.len() > MAX_TREE_ENTRIES {
                report.fail(&entry);
                continue;
            }
            let Ok(local) = fresh_directory(&directory, &entry.name) else {
                report.fail(&entry);
                continue;
            };
            for child in children.into_iter().rev() {
                if child.drive_id == entry.drive_id && child.id != entry.id {
                    stack.push((child, local.clone(), depth + 1));
                } else {
                    report.fail(&child);
                }
            }
            continue;
        }

        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        if !safe_upload_file(&directory, Some(&destination)) {
            report.fail(&entry);
            continue;
        }
        let target = directory.join(crate::downloads::free_name(&directory, &entry.name));
        let started = Instant::now();
        let base_label = tr_with(
            "shared_tab.download_result",
            &[
                ("done", &report.done.to_string()),
                ("failed", &report.failed.to_string()),
            ],
        );
        let result = if demo.is_some() {
            crate::downloads::write_demo_file(&target, None)
                .map(|_| ())
                .map_err(|error| format!("local {:?}", error.kind()))
        } else if let Some(engine) = &engine {
            match crate::downloads::PartFile::create_at(&target, None) {
                Ok(mut part) => {
                    let source = library_file(&entry, None, Instant::now());
                    let result = engine
                        .download_library_file(
                            &source,
                            |bytes| part.write(bytes),
                            |percent| {
                                let _ = progress.send((base_label.clone(), Some(percent)));
                            },
                        )
                        .await;
                    match result {
                        Ok(_) if safe_upload_file(&directory, Some(&destination)) => part
                            .finish()
                            .map(|_| ())
                            .map_err(|error| format!("local {:?}", error.kind())),
                        Ok(_) => Err("local path changed".into()),
                        Err(error) => Err(library_error_status(&error)),
                    }
                }
                Err(error) => Err(format!("local {:?}", error.kind())),
            }
        } else {
            Err("not connected".into())
        };
        match result {
            Ok(()) => {
                report.done += 1;
                log::info!(
                    "library action=download result=ok bytes={} elapsed_ms={}",
                    entry.size,
                    started.elapsed().as_millis()
                );
            }
            Err(status) => {
                report.fail(&entry);
                log::info!(
                    "library action=download result={status} elapsed_ms={}",
                    started.elapsed().as_millis()
                );
            }
        }
        let _ = progress.send((report.label(), None));
    }
    Ok(report)
}

impl ConversationView {
    pub(super) fn pick_bulk_download(&mut self, entries: Vec<DriveEntry>, cx: &mut Context<Self>) {
        if entries.is_empty()
            || self.shared.mutation_running
            || self.shared.upload_busy()
            || self.shared.transfer_picker.is_some()
        {
            return;
        }
        let generation = self.shared.generation;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(destination) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |this, cx| {
                if this.shared.generation != generation
                    || !this.shared_active()
                    || this.shared.scope != SharedScope::Library
                    || this.shared.mutation_running
                    || this.shared.upload_busy()
                    || this.shared.transfer_picker.is_some()
                {
                    return;
                }
                let state = this.app.read(cx);
                let (demo, engine) = (state.mode.demo, state.engine.clone());
                let demo = demo.then(|| this.demo_library.clone());
                let cancelled = this.start_advanced(tr("shared_tab.download_progress"), cx);
                let (sender, progress) = tokio::sync::mpsc::unbounded_channel();
                this.watch_advanced(cancelled.clone(), progress, cx);
                let running = cancelled.clone();
                let receiver = runtime::spawn(download_tree(
                    entries,
                    destination,
                    engine,
                    demo,
                    running,
                    sender,
                ));
                cx.spawn(async move |this, cx| {
                    let result = receiver.await;
                    this.update(cx, |this, cx| {
                        if !this.complete_advanced(&cancelled) {
                            return;
                        }
                        this.notice = Some(match result {
                            Ok(Ok(report)) => report.label(),
                            _ => tr("shared_tab.change_failed"),
                        });
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            })
            .ok();
        })
        .detach();
    }
}

#[cfg(test)]
mod download_tests {
    use super::fresh_directory;
    #[test]
    fn download_directory_never_reuses_existing_names_or_escapes_parent() {
        let path = std::env::temp_dir().join(format!(
            "rusty-library-download-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir(&path).unwrap();
        let first = fresh_directory(&path, "../demo").unwrap();
        let second = fresh_directory(&path, "../demo").unwrap();
        assert_ne!(first, second);
        assert_eq!(first.parent(), Some(path.as_path()));
        assert_eq!(second.parent(), Some(path.as_path()));
        std::fs::remove_dir_all(&path).unwrap();
    }
}
