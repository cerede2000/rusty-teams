//! Pure bounded source plan for a future explicit folder upload.
//!
//! No filesystem APIs, file contents, absolute paths, credentials, or remote
//! calls are present here. A platform-specific collector must produce these
//! observations from no-follow, handle-relative metadata operations and a
//! later reader must independently verify each descriptor, including the
//! original parent chain, before reading or staging bytes. This model is not
//! itself a source-containment guarantee or authorization to perform a write.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::downloads::folder_zip::collision_key;

#[cfg(target_os = "linux")]
pub mod linux_source;

pub const MAX_FOLDER_UPLOAD_NODES: usize = 500;
pub const MAX_FOLDER_UPLOAD_DEPTH: usize = 16;
pub const MAX_FOLDER_UPLOAD_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_FOLDER_UPLOAD_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
// Conservative relative limit; a future remote caller must check the actual
// destination prefix and service quota too. Not a SharePoint quota claim.
const MAX_RELATIVE_UTF16_UNITS: usize = 300;
const MAX_RELATIVE_BYTES: usize = 2048;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct LocalObjectIdentity {
    pub volume: u64,
    pub object: u128,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LocalChangeStamp {
    pub modified: i128,
    pub changed: i128,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LocalFingerprint {
    pub identity: LocalObjectIdentity,
    /// Opaque platform timestamps normalized by the eventual trusted
    /// descriptor collector, not a basis for a strong concurrent snapshot.
    pub stamp: LocalChangeStamp,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LocalFolderUploadKind {
    Directory,
    RegularFile { size: u64, hard_links: u64 },
    Unsupported,
}

/// Metadata observation only. The components include the selected directory
/// name and are never absolute paths. Collectors must reject non-UTF-8
/// components rather than perform a lossy conversion.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalFolderUploadCandidate {
    pub components: Vec<String>,
    pub kind: LocalFolderUploadKind,
    pub fingerprint: Option<LocalFingerprint>,
    pub link_or_reparse: bool,
    pub hidden_or_system: bool,
    pub offline_or_placeholder: bool,
}

impl fmt::Debug for LocalFolderUploadCandidate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalFolderUploadCandidate")
            .field("identity_and_relative_name", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct SelectedLocalFolder {
    pub name: String,
    pub identity: LocalObjectIdentity,
}

/// Intentionally non-descriptive errors: no local file name, path or identity
/// is carried accidentally into logs or download/upload history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderUploadPlanError {
    Stopped,
    InvalidRoot,
    InvalidName,
    UnsupportedSource,
    EmptyFileUnsupported,
    Collision,
    MissingParent,
    Limit,
}

/// Immutable, parent-before-child tree of a single explicitly selected root.
/// No path may be silently dropped, traversed with a link, or renamed.
pub struct LocalFolderUploadPlan {
    entries: Vec<LocalFolderUploadCandidate>,
    file_count: usize,
    directory_count: usize,
    bytes: u64,
}

impl fmt::Debug for LocalFolderUploadPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalFolderUploadPlan")
            .field("files", &self.file_count)
            .field("directories", &self.directory_count)
            .field("bytes", &self.bytes)
            .finish()
    }
}

type Result<T> = std::result::Result<T, FolderUploadPlanError>;

fn check_cancel(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(FolderUploadPlanError::Stopped)
    } else {
        Ok(())
    }
}

/// Additional conservative SharePoint naming restrictions for uploads. See
/// Microsoft Support: Restrictions and limitations in OneDrive and SharePoint.
/// Conditional #/% support is deliberately not assumed; the remote prefix
/// length and library restrictions need a separate exact preflight.
fn upload_collision_key(name: &str, directory: bool, selected_root: bool) -> Result<String> {
    if name.is_empty() || name.len() > 255 {
        return Err(FolderUploadPlanError::InvalidName);
    }
    let key = collision_key(name).map_err(|_| FolderUploadPlanError::InvalidName)?;
    let stem = key.split('.').next().unwrap_or("").trim_end();
    if name.starts_with('.')
        || key.starts_with('.')
        || key.starts_with("~$")
        || key.contains("_VTI_")
        || key == "DESKTOP.INI"
        || matches!(stem, "COM0" | "LPT0")
        || key.contains(['#', '%'])
        || (selected_root && key == "FORMS")
        || (directory && name.starts_with(['゛', 'ဧ']))
    {
        return Err(FolderUploadPlanError::InvalidName);
    }
    Ok(key)
}

impl LocalFolderUploadPlan {
    pub fn new(
        selected: &SelectedLocalFolder,
        mut candidates: Vec<LocalFolderUploadCandidate>,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        check_cancel(cancelled)?;
        if candidates.is_empty() || selected.identity.object == 0 {
            return Err(FolderUploadPlanError::InvalidRoot);
        }
        if candidates.len() > MAX_FOLDER_UPLOAD_NODES {
            return Err(FolderUploadPlanError::Limit);
        }
        upload_collision_key(&selected.name, true, true)?;
        let mut identities = HashSet::new();
        let mut names = HashSet::new();
        let mut paths = HashMap::new();
        let mut root_count = 0usize;
        let mut file_count = 0usize;
        let mut directory_count = 0usize;
        let mut bytes = 0u64;
        for node in &candidates {
            check_cancel(cancelled)?;
            if node.components.is_empty() || node.components[0] != selected.name {
                return Err(FolderUploadPlanError::InvalidRoot);
            }
            if node.components.len() > MAX_FOLDER_UPLOAD_DEPTH
                || node
                    .components
                    .iter()
                    .map(|name| name.len().saturating_add(1))
                    .fold(0usize, usize::saturating_add)
                    > MAX_RELATIVE_BYTES
                || node
                    .components
                    .iter()
                    .map(|name| name.encode_utf16().count().saturating_add(1))
                    .fold(0usize, usize::saturating_add)
                    > MAX_RELATIVE_UTF16_UNITS
            {
                return Err(FolderUploadPlanError::Limit);
            }
            let fingerprint = node
                .fingerprint
                .ok_or(FolderUploadPlanError::UnsupportedSource)?;
            if fingerprint.identity.object == 0
                || fingerprint.identity.volume != selected.identity.volume
                || node.link_or_reparse
                || node.hidden_or_system
                || node.offline_or_placeholder
            {
                return Err(FolderUploadPlanError::UnsupportedSource);
            }
            if !identities.insert(fingerprint.identity) {
                return Err(FolderUploadPlanError::Collision);
            }
            let directory = node.kind == LocalFolderUploadKind::Directory;
            if node.components.len() == 1 {
                root_count += 1;
                if !directory || fingerprint.identity != selected.identity {
                    return Err(FolderUploadPlanError::InvalidRoot);
                }
            }
            let mut key = Vec::with_capacity(node.components.len());
            for (index, name) in node.components.iter().enumerate() {
                let is_dir = directory || index + 1 < node.components.len();
                key.push(upload_collision_key(name, is_dir, index == 0)?);
            }
            if !names.insert(key)
                || paths
                    .insert(node.components.as_slice(), directory)
                    .is_some()
            {
                return Err(FolderUploadPlanError::Collision);
            }
            match node.kind {
                LocalFolderUploadKind::Directory => directory_count += 1,
                LocalFolderUploadKind::RegularFile { size, hard_links } => {
                    // Never read a hard link whose other path is outside the
                    // approved tree. Empty-file service behavior is a separate
                    // supported transport/tenant question, not assumed here.
                    if hard_links != 1 {
                        return Err(FolderUploadPlanError::UnsupportedSource);
                    }
                    if size == 0 {
                        return Err(FolderUploadPlanError::EmptyFileUnsupported);
                    }
                    if size > MAX_FOLDER_UPLOAD_FILE_BYTES {
                        return Err(FolderUploadPlanError::Limit);
                    }
                    bytes = bytes
                        .checked_add(size)
                        .filter(|sum| *sum <= MAX_FOLDER_UPLOAD_TOTAL_BYTES)
                        .ok_or(FolderUploadPlanError::Limit)?;
                    file_count += 1;
                }
                LocalFolderUploadKind::Unsupported => {
                    return Err(FolderUploadPlanError::UnsupportedSource);
                }
            }
        }
        if root_count != 1 {
            return Err(FolderUploadPlanError::InvalidRoot);
        }
        for node in &candidates {
            check_cancel(cancelled)?;
            if node.components.len() > 1
                && paths.get(&node.components[..node.components.len() - 1]) != Some(&true)
            {
                return Err(FolderUploadPlanError::MissingParent);
            }
        }
        // Lexicographic component ordering places each explicit parent before
        // its descendants without flattening or altering the original name.
        candidates.sort_by(|a, b| a.components.cmp(&b.components));
        check_cancel(cancelled)?;
        Ok(Self {
            entries: candidates,
            file_count,
            directory_count,
            bytes,
        })
    }

    pub fn entries(&self) -> &[LocalFolderUploadCandidate] {
        &self.entries
    }
    pub fn root_name(&self) -> &str {
        &self.entries[0].components[0]
    }
    pub fn file_count(&self) -> usize {
        self.file_count
    }
    pub fn directory_count(&self) -> usize {
        self.directory_count
    }
    pub fn total_bytes(&self) -> u64 {
        self.bytes
    }

    /// A later descriptor observation must match the complete recorded
    /// metadata. This comparison alone does not prove a safe open, unchanged
    /// ancestor chain, or stable file bytes.
    pub fn matches_observation(
        &self,
        index: usize,
        observation: &LocalFolderUploadCandidate,
    ) -> bool {
        self.entries.get(index) == Some(observation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(id: u128) -> LocalObjectIdentity {
        LocalObjectIdentity {
            volume: 9,
            object: id,
        }
    }
    fn selected() -> SelectedLocalFolder {
        SelectedLocalFolder {
            name: "Project".into(),
            identity: identity(1),
        }
    }

    fn node(
        id: u128,
        components: &[&str],
        kind: LocalFolderUploadKind,
    ) -> LocalFolderUploadCandidate {
        LocalFolderUploadCandidate {
            components: components.iter().map(|s| s.to_string()).collect(),
            kind,
            fingerprint: Some(LocalFingerprint {
                identity: identity(id),
                stamp: LocalChangeStamp {
                    modified: 12,
                    changed: 13,
                },
            }),
            link_or_reparse: false,
            hidden_or_system: false,
            offline_or_placeholder: false,
        }
    }

    fn folder(id: u128, components: &[&str]) -> LocalFolderUploadCandidate {
        node(id, components, LocalFolderUploadKind::Directory)
    }
    fn file(id: u128, components: &[&str], size: u64) -> LocalFolderUploadCandidate {
        node(
            id,
            components,
            LocalFolderUploadKind::RegularFile {
                size,
                hard_links: 1,
            },
        )
    }

    fn root() -> LocalFolderUploadCandidate {
        folder(1, &["Project"])
    }
    fn plan(nodes: Vec<LocalFolderUploadCandidate>) -> Result<LocalFolderUploadPlan> {
        LocalFolderUploadPlan::new(&selected(), nodes, &AtomicBool::new(false))
    }

    #[test]
    fn folder_upload_plan_preserves_exact_hierarchy_empty_directories_and_counts() {
        let nested = file(4, &["Project", "Design", "Résumé.docx"], 29);
        let source = vec![
            nested.clone(),
            folder(3, &["Project", "Empty"]),
            root(),
            folder(2, &["Project", "Design"]),
            file(5, &["Project", "Report.xlsx"], 13),
        ];
        let plan = plan(source).unwrap();
        assert_eq!(plan.root_name(), "Project");
        assert_eq!(
            (
                plan.directory_count(),
                plan.file_count(),
                plan.total_bytes()
            ),
            (3, 2, 42)
        );
        assert_eq!(
            plan.entries()
                .iter()
                .map(|entry| entry.components.join("/"))
                .collect::<Vec<_>>(),
            [
                "Project",
                "Project/Design",
                "Project/Design/Résumé.docx",
                "Project/Empty",
                "Project/Report.xlsx"
            ]
        );
        assert!(plan.matches_observation(2, &nested));
        let mut changed = nested.clone();
        changed.fingerprint.as_mut().unwrap().stamp.changed += 1;
        assert!(!plan.matches_observation(2, &changed));
        assert!(!plan.matches_observation(99, &nested));
        assert!(!format!("{plan:?}").contains("Résumé"));
        let empty =
            super::LocalFolderUploadPlan::new(&selected(), vec![root()], &AtomicBool::new(false))
                .unwrap();
        assert_eq!(
            (
                empty.directory_count(),
                empty.file_count(),
                empty.total_bytes()
            ),
            (1, 0, 0)
        );
    }

    #[test]
    fn folder_upload_plan_refuses_invalid_names_aliases_and_missing_parents() {
        for name in [
            "..",
            "a/b",
            "a\\b",
            "~$temp.docx",
            "_vti_data",
            "desktop.ini",
            ".secret",
            "CON.txt",
            "COM0.txt",
            "LPT0",
            "\u{202e}name",
            "Ｓ#",
            "name%2F",
            "A:stream",
            "trailing.",
            "trailing ",
        ] {
            assert_eq!(
                plan(vec![root(), file(2, &["Project", name], 1)]).unwrap_err(),
                FolderUploadPlanError::InvalidName,
                "{name}"
            );
        }
        for (one, two) in [
            ("Report", "report"),
            ("Résumé", "Re\u{301}sume\u{301}"),
            ("straße", "STRASSE"),
            ("Folder", "Ｆolder"),
        ] {
            assert_eq!(
                plan(vec![
                    root(),
                    folder(2, &["Project", one]),
                    file(3, &["Project", two], 1)
                ])
                .unwrap_err(),
                FolderUploadPlanError::Collision
            );
        }
        assert_eq!(
            plan(vec![root(), file(2, &["Project", "Missing", "x"], 1)]).unwrap_err(),
            FolderUploadPlanError::MissingParent
        );
        assert_eq!(
            plan(vec![
                root(),
                file(2, &["Project", "File"], 1),
                file(3, &["Project", "File", "child"], 1)
            ])
            .unwrap_err(),
            FolderUploadPlanError::MissingParent
        );
        assert_eq!(
            plan(vec![root(), folder(2, &["Other"])]).unwrap_err(),
            FolderUploadPlanError::InvalidRoot
        );
        assert_eq!(
            plan(vec![folder(2, &["Project"])]).unwrap_err(),
            FolderUploadPlanError::InvalidRoot
        );
    }

    #[test]
    fn folder_upload_plan_refuses_unsafe_source_metadata_and_unknown_identity() {
        let original = file(2, &["Project", "Report"], 1);
        let mut variants = Vec::new();
        let mut value = original.clone();
        value.link_or_reparse = true;
        variants.push(value);
        let mut value = original.clone();
        value.hidden_or_system = true;
        variants.push(value);
        let mut value = original.clone();
        value.offline_or_placeholder = true;
        variants.push(value);
        let mut value = original.clone();
        value.fingerprint = None;
        variants.push(value);
        let mut value = original.clone();
        value.fingerprint.as_mut().unwrap().identity.volume = 10;
        variants.push(value);
        let mut value = original.clone();
        value.kind = LocalFolderUploadKind::Unsupported;
        variants.push(value);
        let mut value = original.clone();
        value.kind = LocalFolderUploadKind::RegularFile {
            size: 1,
            hard_links: 2,
        };
        variants.push(value);
        for value in variants {
            assert_eq!(
                plan(vec![root(), value]).unwrap_err(),
                FolderUploadPlanError::UnsupportedSource
            );
        }
        assert_eq!(
            plan(vec![
                root(),
                file(2, &["Project", "One"], 1),
                file(2, &["Project", "Two"], 1)
            ])
            .unwrap_err(),
            FolderUploadPlanError::Collision
        );
        assert_eq!(
            plan(vec![root(), file(2, &["Project", "Empty"], 0)]).unwrap_err(),
            FolderUploadPlanError::EmptyFileUnsupported
        );
        let mut linked = root();
        linked.link_or_reparse = true;
        assert_eq!(
            plan(vec![linked]).unwrap_err(),
            FolderUploadPlanError::UnsupportedSource
        );
    }

    #[test]
    fn folder_upload_plan_limits_total_size_count_depth_and_cancellation() {
        assert_eq!(
            plan(vec![
                root(),
                file(2, &["Project", "Big"], MAX_FOLDER_UPLOAD_FILE_BYTES + 1)
            ])
            .unwrap_err(),
            FolderUploadPlanError::Limit
        );
        let mut many = vec![root()];
        for i in 0..5 {
            many.push(file(
                (i + 2) as u128,
                &["Project", &format!("Part{i}")],
                MAX_FOLDER_UPLOAD_FILE_BYTES,
            ));
        }
        assert_eq!(plan(many).unwrap_err(), FolderUploadPlanError::Limit);
        let mut many = vec![root()];
        for i in 0..MAX_FOLDER_UPLOAD_NODES {
            many.push(file((i + 2) as u128, &["Project", &format!("File{i}")], 1));
        }
        assert_eq!(plan(many).unwrap_err(), FolderUploadPlanError::Limit);
        let mut deep = vec!["Project"];
        deep.extend(std::iter::repeat_n("a", MAX_FOLDER_UPLOAD_DEPTH));
        assert_eq!(
            plan(vec![root(), file(2, &deep, 1)]).unwrap_err(),
            FolderUploadPlanError::Limit
        );
        let long = "a".repeat(200);
        assert_eq!(
            plan(vec![root(), file(2, &["Project", &long, &long], 1)]).unwrap_err(),
            FolderUploadPlanError::Limit
        );
        assert_eq!(
            LocalFolderUploadPlan::new(&selected(), vec![root()], &AtomicBool::new(true))
                .unwrap_err(),
            FolderUploadPlanError::Stopped
        );
    }
}
