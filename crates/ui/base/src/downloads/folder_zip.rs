//! Local archive preparation only. No Graph calls, picker or download-history
//! integration. The future caller must provide independently verified bytes
//! and keep its session/context current until publication.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_normalization::UnicodeNormalization;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use super::{BulkDestination, PartFile};

const MAX_ENTRIES: usize = 500;
const MAX_DEPTH: usize = 16;
const MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderZipKind {
    Folder,
    File { size: u64 },
}

#[derive(Clone, Debug)]
pub struct FolderZipEntry {
    pub id: String,
    pub components: Vec<String>,
    pub kind: FolderZipKind,
}

/// An immutable, complete, validated plan. Validation happens before staging
/// any filesystem object; the caller cannot inject a raw ZIP entry path.
pub struct FolderZipPlan {
    entries: Vec<FolderZipEntry>,
    total: u64,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid folder archive plan or content",
    )
}

fn component_ok(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 255
        || name.trim() != name
        || name.ends_with('.')
        || matches!(name, "." | "..")
        || name.chars().any(|c| {
            c.is_control()
                || get_general_category(c) == GeneralCategory::Format
                || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !(matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|p| {
        stem.strip_prefix(*p).is_some_and(|s| {
            matches!(
                s,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    }))
}

fn collision_key(name: &str) -> io::Result<String> {
    let normalized: String = name.nfkc().collect();
    if !component_ok(name) || !component_ok(&normalized) {
        return Err(invalid());
    }
    // A conservative cross-platform collision check, not a promise that
    // every conceivable extractor/filesystem has identical Unicode rules.
    let key: String = normalized
        .chars()
        .flat_map(char::to_uppercase)
        .nfkc()
        .collect();
    if !component_ok(&key) {
        return Err(invalid());
    }
    Ok(key)
}

impl FolderZipPlan {
    pub fn new(mut entries: Vec<FolderZipEntry>) -> io::Result<Self> {
        if entries.is_empty() || entries.len() > MAX_ENTRIES {
            return Err(invalid());
        }
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        let mut paths = HashMap::new();
        let mut total = 0u64;
        for entry in &entries {
            if entry.id.is_empty()
                || entry.id.len() > 512
                || !entry
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'!' | b'-' | b'_'))
                || !ids.insert(entry.id.as_str())
                || entry.components.is_empty()
                || entry.components.len() > MAX_DEPTH
                || entry.components.iter().map(|p| p.len() + 1).sum::<usize>() > MAX_PATH_BYTES
            {
                return Err(invalid());
            }
            let key = entry
                .components
                .iter()
                .map(|c| collision_key(c))
                .collect::<io::Result<Vec<_>>>()?;
            if !names.insert(key)
                || paths
                    .insert(entry.components.as_slice(), entry.kind)
                    .is_some()
            {
                return Err(invalid());
            }
            if let FolderZipKind::File { size } = entry.kind {
                total = total
                    .checked_add(size)
                    .filter(|sum| *sum <= MAX_BYTES)
                    .ok_or_else(invalid)?;
            }
        }
        // Exactly one root and every raw parent must be an explicit directory.
        let roots: Vec<_> = entries.iter().filter(|e| e.components.len() == 1).collect();
        if roots.len() != 1 || roots[0].kind != FolderZipKind::Folder {
            return Err(invalid());
        }
        for entry in &entries {
            if entry.components.len() > 1
                && paths.get(&entry.components[..entry.components.len() - 1])
                    != Some(&FolderZipKind::Folder)
            {
                return Err(invalid());
            }
        }
        // Parent-before-child canonical order. Preserve original names, never
        // sanitize/truncate inner paths or merge colliding entries.
        entries.sort_by(|a, b| a.components.cmp(&b.components));
        Ok(Self { entries, total })
    }

    pub fn total_file_bytes(&self) -> u64 {
        self.total
    }
}

fn check_cancel(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "folder archive cancelled",
        ))
    } else {
        Ok(())
    }
}

/// Write one new local ZIP through the existing guarded no-clobber publisher.
/// This synchronous primitive has no network or user-facing caller. A future
/// asynchronous orchestrator must bound its readers and overall time; this
/// function bounds emitted bytes, not a blocking reader's latency.
pub fn write_folder_zip<R: Read>(
    plan: &FolderZipPlan,
    target: &Path,
    destination: BulkDestination,
    cancelled: &AtomicBool,
    mut open_file: impl FnMut(&FolderZipEntry) -> io::Result<R>,
) -> io::Result<PathBuf> {
    check_cancel(cancelled)?;
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(invalid)?;
    collision_key(name)?;
    if !target
        .extension()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("zip"))
    {
        return Err(invalid());
    }
    let mut part = PartFile::create_bulk(target, destination)?;
    let mut total = 0u64;
    {
        let mut zip = ZipWriter::new(part.file.as_file_mut()).set_auto_large_file();
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let mut buffer = vec![0u8; 64 * 1024];
        for entry in &plan.entries {
            check_cancel(cancelled)?;
            let path = entry.components.join("/");
            match entry.kind {
                FolderZipKind::Folder => {
                    zip.add_directory(path, opts.unix_permissions(0o755))
                        .map_err(|_| invalid())?;
                }
                FolderZipKind::File { size } => {
                    let mut reader = open_file(entry)?;
                    check_cancel(cancelled)?;
                    zip.start_file(
                        path,
                        opts.unix_permissions(0o644)
                            .large_file(size >= u32::MAX as u64),
                    )
                    .map_err(|_| invalid())?;
                    let mut remaining = size;
                    while remaining != 0 {
                        check_cancel(cancelled)?;
                        let want = remaining.min(buffer.len() as u64) as usize;
                        let n = reader.read(&mut buffer[..want])?;
                        check_cancel(cancelled)?;
                        if n == 0 || n > want {
                            return Err(invalid());
                        }
                        zip.write_all(&buffer[..n])?;
                        remaining -= n as u64;
                        total = total
                            .checked_add(n as u64)
                            .filter(|sum| *sum <= plan.total)
                            .ok_or_else(invalid)?;
                    }
                    // Require an exact EOF, including empty files. Do not silently
                    // truncate a source whose bytes exceed the validated metadata.
                    check_cancel(cancelled)?;
                    if reader.read(&mut buffer[..1])? != 0 {
                        return Err(invalid());
                    }
                    check_cancel(cancelled)?;
                }
            }
        }
        if total != plan.total {
            return Err(invalid());
        }
        check_cancel(cancelled)?;
        zip.finish().map_err(|_| invalid())?;
    }
    check_cancel(cancelled)?;
    // No signed URL is used as origin metadata. This inherits PartFile's
    // directory identity checks and no-replace semantics, not an atomic
    // malicious directory-swap guarantee or an fsync durability guarantee.
    part.finish_bulk_from(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Cursor};
    use zip::ZipArchive;

    fn entry(id: &str, path: &[&str], kind: FolderZipKind) -> FolderZipEntry {
        FolderZipEntry {
            id: id.into(),
            components: path.iter().map(|s| (*s).into()).collect(),
            kind,
        }
    }

    fn fixture() -> FolderZipPlan {
        FolderZipPlan::new(vec![
            entry(
                "file",
                &["Archive", "Nested", "Résumé.txt"],
                FolderZipKind::File { size: 3 },
            ),
            entry("root", &["Archive"], FolderZipKind::Folder),
            entry("nested", &["Archive", "Nested"], FolderZipKind::Folder),
            entry("empty", &["Archive", "Vide"], FolderZipKind::Folder),
            entry(
                "zero",
                &["Archive", "zero.txt"],
                FolderZipKind::File { size: 0 },
            ),
        ])
        .unwrap()
    }

    fn no_parts(directory: &Path) {
        assert!(
            fs::read_dir(directory).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".part"))
        );
    }

    #[test]
    fn folder_zip_preserves_exact_hierarchy_and_never_clobbers() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("Archive.zip");
        let approved = BulkDestination::confirm(directory.path()).unwrap();
        fs::write(&target, b"existing").unwrap();
        let path = write_folder_zip(
            &fixture(),
            &target,
            approved,
            &AtomicBool::new(false),
            |entry| {
                Ok(Cursor::new(if entry.id == "file" {
                    b"abc".to_vec()
                } else {
                    Vec::new()
                }))
            },
        )
        .unwrap();
        assert_ne!(path, target);
        assert_eq!(fs::read(&target).unwrap(), b"existing");
        no_parts(directory.path());
        let mut zip = ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
        assert_eq!(zip.len(), 5);
        assert!(zip.by_name("Archive/Vide/").unwrap().is_dir());
        assert!(zip.by_name("Archive/Nested/").unwrap().is_dir());
        assert_eq!(zip.by_name("Archive/zero.txt").unwrap().size(), 0);
        let mut bytes = Vec::new();
        zip.by_name("Archive/Nested/Résumé.txt")
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"abc");
    }

    #[test]
    fn folder_zip_rejects_unsafe_names_aliases_and_missing_parents() {
        for name in [
            "..",
            ".",
            "",
            "a/b",
            "a\\b",
            "CON.txt",
            "com¹.txt",
            "x:secret",
            "x\u{202e}txt",
            "x\u{200b}",
            "trailing.",
            "trailing ",
            "ＣＯＮ.txt",
            "x／y",
            "x：y",
        ] {
            assert!(
                FolderZipPlan::new(vec![
                    entry("r", &["Archive"], FolderZipKind::Folder),
                    entry("f", &["Archive", name], FolderZipKind::File { size: 0 }),
                ])
                .is_err(),
                "{name:?}"
            );
        }
        for (one, two) in [
            ("Report", "report"),
            ("Résumé", "Re\u{301}sume\u{301}"),
            ("straße", "STRASSE"),
        ] {
            assert!(
                FolderZipPlan::new(vec![
                    entry("r", &["Archive"], FolderZipKind::Folder),
                    entry("a", &["Archive", one], FolderZipKind::Folder),
                    entry("b", &["Archive", two], FolderZipKind::File { size: 0 }),
                ])
                .is_err()
            );
        }
        assert!(
            FolderZipPlan::new(vec![
                entry("r", &["Archive"], FolderZipKind::Folder),
                entry(
                    "f",
                    &["Archive", "Missing", "x"],
                    FolderZipKind::File { size: 0 }
                ),
            ])
            .is_err()
        );
        assert!(
            FolderZipPlan::new(vec![
                entry("r", &["Archive"], FolderZipKind::Folder),
                entry(
                    "f",
                    &["Archive", "x"],
                    FolderZipKind::File {
                        size: MAX_BYTES + 1
                    }
                ),
            ])
            .is_err()
        );
    }

    #[test]
    fn folder_zip_short_long_read_error_or_cancel_never_publish() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("Archive.zip");
        for bytes in [b"ab".to_vec(), b"abcd".to_vec()] {
            let approved = BulkDestination::confirm(directory.path()).unwrap();
            assert!(
                write_folder_zip(
                    &fixture(),
                    &target,
                    approved,
                    &AtomicBool::new(false),
                    |_| Ok(Cursor::new(bytes.clone()))
                )
                .is_err()
            );
            assert!(!target.exists());
            no_parts(directory.path());
        }
        let approved = BulkDestination::confirm(directory.path()).unwrap();
        assert!(
            write_folder_zip(
                &fixture(),
                &target,
                approved,
                &AtomicBool::new(false),
                |_| -> io::Result<Cursor<Vec<u8>>> {
                    Err(io::Error::other("synthetic read error"))
                }
            )
            .is_err()
        );
        assert!(!target.exists());
        no_parts(directory.path());

        struct CancelOnEof<'a>(&'a AtomicBool, Cursor<Vec<u8>>);
        impl Read for CancelOnEof<'_> {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                let read = self.1.read(bytes)?;
                if read == 0 {
                    self.0.store(true, Ordering::Release);
                }
                Ok(read)
            }
        }
        let cancel = AtomicBool::new(false);
        let approved = BulkDestination::confirm(directory.path()).unwrap();
        assert!(
            write_folder_zip(&fixture(), &target, approved, &cancel, |_| Ok(CancelOnEof(
                &cancel,
                Cursor::new(b"abc".to_vec())
            )))
            .is_err()
        );
        assert!(!target.exists());
        no_parts(directory.path());
    }

    #[test]
    fn folder_zip_destination_replacement_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let approved_path = directory.path().join("approved");
        fs::create_dir(&approved_path).unwrap();
        let target = approved_path.join("Archive.zip");
        let approved = BulkDestination::confirm(&approved_path).unwrap();
        fs::rename(&approved_path, directory.path().join("original")).unwrap();
        fs::create_dir(&approved_path).unwrap();
        assert!(
            write_folder_zip(
                &fixture(),
                &target,
                approved,
                &AtomicBool::new(false),
                |_| Ok(Cursor::new(b"abc".to_vec()))
            )
            .is_err()
        );
        assert!(!target.exists());
        no_parts(&approved_path);
    }
}
