//! Linux metadata-only source inventory. No filesystem contents are read.
//!
//! The selected physical root is opened without following any symlink or
//! magic link. Every descendant lookup is handle-relative and cannot cross a
//! mount. O_PATH descriptors pin the exact objects; no ordinary file is opened
//! for reading at this stage. Unsupported kernels/filesystems fail closed.
//! This is an observed tree, not an atomic filesystem snapshot.
//
// Interface remains unwired: no picker, upload, or real tenant operation.

use std::{
    collections::HashSet,
    ffi::{CStr, CString},
    fmt,
    fs::{File, Metadata},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

mod staging;
pub use staging::StagedLinuxFolderUpload;

use super::{
    FolderUploadPlanError, LocalChangeStamp, LocalFingerprint, LocalFolderUploadCandidate,
    LocalFolderUploadKind, LocalFolderUploadPlan, LocalObjectIdentity, MAX_FOLDER_UPLOAD_DEPTH,
    MAX_FOLDER_UPLOAD_FILE_BYTES, MAX_FOLDER_UPLOAD_NODES, MAX_FOLDER_UPLOAD_TOTAL_BYTES,
    SelectedLocalFolder, upload_collision_key,
};

// Linux UAPI linux/openat2.h. Use no runtime fallback if the kernel does not
// support these constraints. An O_PATH|O_NOFOLLOW final symlink is possible
// with RESOLVE_NO_SYMLINKS; the descriptor's actual facet is always checked.
const RESOLVE_NO_XDEV: u64 = 0x01;
const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;
const ROOT_RESOLVE: u64 = RESOLVE_NO_MAGICLINKS | RESOLVE_NO_SYMLINKS;
const CHILD_RESOLVE: u64 = ROOT_RESOLVE | RESOLVE_BENEATH | RESOLVE_NO_XDEV;
const MAX_ROOT_PATH_BYTES: usize = 4096;
const METADATA_DEADLINE: Duration = Duration::from_secs(60);

// Linux UAPI linux/magic.h. Initial narrow allowlist, not a guarantee of
// stable mutable bytes. No FUSE, network, procfs or unknown filesystem.
const EXT_FAMILY_MAGIC: u64 = 0xef53;
const XFS_MAGIC: u64 = 0x58465342;
const BTRFS_MAGIC: u64 = 0x9123683e;
const TMPFS_MAGIC: u64 = 0x01021994;

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinuxFolderSourceError {
    Plan(FolderUploadPlanError),
    InvalidRoot,
    UnsafePath,
    UnsupportedKernel,
    UnsupportedFilesystem,
    Changed,
    Stopped,
    TimedOut,
    Unavailable,
}

impl From<FolderUploadPlanError> for LinuxFolderSourceError {
    fn from(error: FolderUploadPlanError) -> Self {
        if error == FolderUploadPlanError::Stopped {
            Self::Stopped
        } else {
            Self::Plan(error)
        }
    }
}

type Result<T> = std::result::Result<T, LinuxFolderSourceError>;

fn check(cancelled: &AtomicBool, deadline: Instant) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(LinuxFolderSourceError::Stopped)
    } else if Instant::now() >= deadline {
        Err(LinuxFolderSourceError::TimedOut)
    } else {
        Ok(())
    }
}

fn openat2(dir: i32, path: &CStr, flags: i32, resolve: u64) -> Result<File> {
    let how = OpenHow {
        flags: flags as u64,
        mode: 0,
        resolve,
    };
    // SAFETY: Linux openat2 takes a NUL-terminated path, a repr(C) open_how
    // of exactly three u64 fields, and its size. Both pointers are valid
    // for the syscall; mode is zero and no create flags are supplied.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir as libc::c_long,
            path.as_ptr(),
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        return Err(match io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOSYS | libc::EINVAL | libc::E2BIG) => {
                LinuxFolderSourceError::UnsupportedKernel
            }
            Some(libc::EXDEV | libc::ELOOP) => LinuxFolderSourceError::UnsafePath,
            _ => LinuxFolderSourceError::Unavailable,
        });
    }
    // SAFETY: a successful openat2 returns a new owned fd. File closes it.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

fn filesystem_supported(file: &File) -> Result<()> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the live fd and output buffer are valid. Only initialized on
    // success; no filesystem path is resolved.
    if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(LinuxFolderSourceError::Unavailable);
    }
    let kind = unsafe { stat.assume_init() }.f_type as u64;
    if matches!(
        kind,
        EXT_FAMILY_MAGIC | XFS_MAGIC | BTRFS_MAGIC | TMPFS_MAGIC
    ) {
        Ok(())
    } else {
        Err(LinuxFolderSourceError::UnsupportedFilesystem)
    }
}

fn root_name(path: &Path) -> Result<String> {
    let raw = path.as_os_str().as_bytes();
    if !path.is_absolute()
        || raw.len() > MAX_ROOT_PATH_BYTES
        || raw.contains(&0)
        || std::str::from_utf8(raw).is_err()
        || raw
            .split(|b| *b == b'/')
            .any(|part| matches!(part, b"." | b".."))
    {
        return Err(LinuxFolderSourceError::InvalidRoot);
    }
    let name = path
        .file_name()
        .and_then(|part| part.to_str())
        .ok_or(LinuxFolderSourceError::InvalidRoot)?;
    upload_collision_key(name, true, true)?;
    Ok(name.into())
}

fn open_root(path: &Path) -> Result<File> {
    root_name(path)?;
    let raw = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| LinuxFolderSourceError::InvalidRoot)?;
    let file = openat2(
        libc::AT_FDCWD,
        &raw,
        libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        ROOT_RESOLVE,
    )?;
    filesystem_supported(&file)?;
    Ok(file)
}

fn stamp(seconds: i64, nanos: i64) -> i128 {
    i128::from(seconds) * 1_000_000_000 + i128::from(nanos)
}

fn observation(metadata: &Metadata, components: Vec<String>) -> Result<LocalFolderUploadCandidate> {
    let kind = if metadata.is_dir() {
        LocalFolderUploadKind::Directory
    } else if metadata.is_file() {
        LocalFolderUploadKind::RegularFile {
            size: metadata.size(),
            hard_links: metadata.nlink(),
        }
    } else {
        return Err(FolderUploadPlanError::UnsupportedSource.into());
    };
    let name = components
        .last()
        .ok_or(LinuxFolderSourceError::InvalidRoot)?;
    upload_collision_key(
        name,
        kind == LocalFolderUploadKind::Directory,
        components.len() == 1,
    )?;
    let identity = LocalObjectIdentity {
        volume: metadata.dev(),
        object: u128::from(metadata.ino()),
    };
    if identity.object == 0 {
        return Err(FolderUploadPlanError::UnsupportedSource.into());
    }
    if let LocalFolderUploadKind::RegularFile { size, hard_links } = kind {
        if hard_links != 1 {
            return Err(FolderUploadPlanError::UnsupportedSource.into());
        }
        if size == 0 {
            return Err(FolderUploadPlanError::EmptyFileUnsupported.into());
        }
        if size > MAX_FOLDER_UPLOAD_FILE_BYTES {
            return Err(FolderUploadPlanError::Limit.into());
        }
    }
    Ok(LocalFolderUploadCandidate {
        components,
        kind,
        fingerprint: Some(LocalFingerprint {
            identity,
            stamp: LocalChangeStamp {
                modified: stamp(metadata.mtime(), metadata.mtime_nsec()),
                changed: stamp(metadata.ctime(), metadata.ctime_nsec()),
            },
        }),
        link_or_reparse: false,
        hidden_or_system: false,
        offline_or_placeholder: false,
    })
}

fn inspect(file: &File, components: Vec<String>) -> Result<LocalFolderUploadCandidate> {
    let metadata = file
        .metadata()
        .map_err(|_| LinuxFolderSourceError::Unavailable)?;
    observation(&metadata, components)
}

fn child_open(parent: &File, name: &str) -> Result<File> {
    // All name components are checked before the lookup. slash and traversal
    // are never interpolated from an unverified directory entry.
    upload_collision_key(name, false, false)?;
    let name = CString::new(name).map_err(|_| LinuxFolderSourceError::UnsafePath)?;
    openat2(
        parent.as_raw_fd(),
        &name,
        libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        CHILD_RESOLVE,
    )
}

struct DirectoryStream(*mut libc::DIR);
impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: this guard uniquely owns a non-null fdopendir result.
        unsafe {
            libc::closedir(self.0);
        }
    }
}

fn directory_names(
    dir: &File,
    cap: usize,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<Vec<String>> {
    check(cancelled, deadline)?;
    // Open a fresh directory description, not dup(), which shares the
    // directory offset. "." is a constant relative to the pinned dirfd.
    let readable = openat2(
        dir.as_raw_fd(),
        c".",
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        CHILD_RESOLVE,
    )?;
    let raw = readable.into_raw_fd();
    // SAFETY: raw is a new, readable directory fd. fdopendir transfers its
    // ownership on success; on failure ownership remains with the caller.
    let stream = unsafe { libc::fdopendir(raw) };
    if stream.is_null() {
        unsafe {
            libc::close(raw);
        }
        return Err(LinuxFolderSourceError::Unavailable);
    }
    let stream = DirectoryStream(stream);
    let mut names = Vec::new();
    loop {
        check(cancelled, deadline)?;
        // SAFETY: guarded stream is live and exclusively used by this loop.
        // POSIX requires errno=0 to distinguish EOF from a readdir error.
        let ptr = unsafe {
            *libc::__errno_location() = 0;
            libc::readdir(stream.0)
        };
        if ptr.is_null() {
            if unsafe { *libc::__errno_location() } != 0 {
                return Err(LinuxFolderSourceError::Unavailable);
            }
            break;
        }
        // Linux dirent records are variable-length. Use d_reclen and the
        // actual offset of d_name; do not form a reference to libc's entire
        // nominal 256-byte array or read padding after the first NUL.
        // SAFETY: readdir returned a valid record until the next call; the
        // fixed d_reclen header is present. Read a bounded byte at a time
        // only within that record, stopping at its NUL terminator.
        let record_len = unsafe { std::ptr::addr_of!((*ptr).d_reclen).read_unaligned() } as usize;
        let offset = std::mem::offset_of!(libc::dirent, d_name);
        let available = record_len
            .checked_sub(offset)
            .filter(|n| *n > 0)
            .ok_or(LinuxFolderSourceError::UnsafePath)?
            .min(256);
        let name = unsafe { std::ptr::addr_of!((*ptr).d_name).cast::<u8>() };
        let mut bytes = Vec::new();
        let mut terminated = false;
        for index in 0..available {
            let byte = unsafe { name.add(index).read() };
            if byte == 0 {
                terminated = true;
                break;
            }
            bytes.push(byte);
        }
        if !terminated {
            return Err(LinuxFolderSourceError::UnsafePath);
        }
        if matches!(bytes.as_slice(), b"." | b"..") {
            continue;
        }
        if names.len() >= cap {
            return Err(FolderUploadPlanError::Limit.into());
        }
        let name = String::from_utf8(bytes).map_err(|_| FolderUploadPlanError::InvalidName)?;
        upload_collision_key(&name, false, false)?;
        names.push(name);
    }
    check(cancelled, deadline)?;
    names.sort();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(FolderUploadPlanError::Collision.into());
    }
    Ok(names)
}

struct PinnedNode {
    candidate: LocalFolderUploadCandidate,
    file: File,
}

/// Owns the observed O_PATH handles. Names/counts are exposed only via the
/// pure immutable plan. No absolute root path, descriptors or bytes are
/// exposed. A separate post-confirmation stage may reopen them; there is
/// deliberately no picker or remote upload wiring yet.
pub struct LinuxFolderUploadSource {
    root: PathBuf,
    plan: LocalFolderUploadPlan,
    pinned: Vec<PinnedNode>,
}

impl fmt::Debug for LinuxFolderUploadSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LinuxFolderUploadSource")
            .field("plan", &self.plan)
            .finish()
    }
}

impl LinuxFolderUploadSource {
    /// Metadata-only scan after a caller's explicit folder selection, no file
    /// data read and no cloud operation. Root must be an absolute physical
    /// no-symlink path; unsupported or unsafe sources fail for the whole plan.
    pub fn collect(root: &Path, cancelled: &AtomicBool) -> Result<Self> {
        let deadline = Instant::now() + METADATA_DEADLINE;
        check(cancelled, deadline)?;
        let name = root_name(root)?;
        let file = open_root(root)?;
        let candidate = inspect(&file, vec![name.clone()])?;
        if candidate.kind != LocalFolderUploadKind::Directory {
            return Err(LinuxFolderSourceError::InvalidRoot);
        }
        let identity = candidate
            .fingerprint
            .ok_or(LinuxFolderSourceError::InvalidRoot)?
            .identity;
        let mut pinned = vec![PinnedNode { candidate, file }];
        let mut seen = HashSet::from([identity]);
        let mut pending = vec![0usize];
        let mut total = 0u64;
        while let Some(index) = pending.pop() {
            check(cancelled, deadline)?;
            let components = pinned[index].candidate.components.clone();
            let names = directory_names(
                &pinned[index].file,
                MAX_FOLDER_UPLOAD_NODES - pinned.len(),
                cancelled,
                deadline,
            )?;
            if inspect(&pinned[index].file, components.clone())? != pinned[index].candidate {
                return Err(LinuxFolderSourceError::Changed);
            }
            if !names.is_empty() && components.len() >= MAX_FOLDER_UPLOAD_DEPTH {
                return Err(FolderUploadPlanError::Limit.into());
            }
            for name in names {
                check(cancelled, deadline)?;
                let mut path = components.clone();
                path.push(name);
                if path
                    .iter()
                    .map(|name| name.len().saturating_add(1))
                    .fold(0usize, usize::saturating_add)
                    > super::MAX_RELATIVE_BYTES
                    || path
                        .iter()
                        .map(|name| name.encode_utf16().count().saturating_add(1))
                        .fold(0usize, usize::saturating_add)
                        > super::MAX_RELATIVE_UTF16_UNITS
                {
                    return Err(FolderUploadPlanError::Limit.into());
                }
                let file = child_open(&pinned[index].file, path.last().expect("explicit child"))?;
                let candidate = inspect(&file, path)?;
                let observed_identity = candidate
                    .fingerprint
                    .ok_or(FolderUploadPlanError::UnsupportedSource)?
                    .identity;
                if observed_identity.volume != identity.volume {
                    return Err(FolderUploadPlanError::UnsupportedSource.into());
                }
                if !seen.insert(observed_identity) {
                    return Err(FolderUploadPlanError::Collision.into());
                }
                match candidate.kind {
                    LocalFolderUploadKind::Directory => pending.push(pinned.len()),
                    LocalFolderUploadKind::RegularFile { size, .. } => {
                        total = total
                            .checked_add(size)
                            .filter(|sum| *sum <= MAX_FOLDER_UPLOAD_TOTAL_BYTES)
                            .ok_or(FolderUploadPlanError::Limit)?;
                    }
                    LocalFolderUploadKind::Unsupported => {
                        return Err(FolderUploadPlanError::UnsupportedSource.into());
                    }
                }
                pinned.push(PinnedNode { candidate, file });
            }
        }
        let plan = LocalFolderUploadPlan::new(
            &SelectedLocalFolder { name, identity },
            pinned.iter().map(|node| node.candidate.clone()).collect(),
            cancelled,
        )?;
        pinned.sort_by(|a, b| a.candidate.components.cmp(&b.candidate.components));
        let source = Self {
            root: root.to_path_buf(),
            plan,
            pinned,
        };
        source.revalidate_until(cancelled, deadline)?;
        Ok(source)
    }

    pub fn plan(&self) -> &LocalFolderUploadPlan {
        &self.plan
    }

    /// Reobserve the exact physical root, every held and freshly resolved
    /// descriptor, and every directory's direct names. No ordinary file is
    /// read. The check is cooperative, not an atomic tree snapshot.
    pub fn revalidate(&self, cancelled: &AtomicBool) -> Result<()> {
        self.revalidate_until(cancelled, Instant::now() + METADATA_DEADLINE)
    }

    fn revalidate_until(&self, cancelled: &AtomicBool, deadline: Instant) -> Result<()> {
        check(cancelled, deadline)?;
        let fresh_root = open_root(&self.root)?;
        let root = &self.pinned[0].candidate;
        if inspect(&fresh_root, root.components.clone())? != *root {
            return Err(LinuxFolderSourceError::Changed);
        }
        for (index, node) in self.pinned.iter().enumerate() {
            check(cancelled, deadline)?;
            let components = &node.candidate.components;
            let resolved = if index == 0 {
                fresh_root
                    .try_clone()
                    .map_err(|_| LinuxFolderSourceError::Unavailable)?
            } else {
                // Resolve and compare the actual direct parent first. The
                // child lookup itself is a single component from that held
                // descriptor, and we compare the parent again afterwards.
                // All ancestor components are validated relative names.
                let parent_components = &components[..components.len() - 1];
                let parent_node = self
                    .pinned
                    .iter()
                    .find(|candidate| {
                        candidate.candidate.components.as_slice() == parent_components
                    })
                    .ok_or(LinuxFolderSourceError::Changed)?;
                let parent = if parent_components.len() == 1 {
                    fresh_root
                        .try_clone()
                        .map_err(|_| LinuxFolderSourceError::Unavailable)?
                } else {
                    let path = CString::new(parent_components[1..].join("/"))
                        .map_err(|_| LinuxFolderSourceError::UnsafePath)?;
                    openat2(
                        fresh_root.as_raw_fd(),
                        &path,
                        libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                        CHILD_RESOLVE,
                    )?
                };
                if inspect(&parent, parent_components.to_vec())? != parent_node.candidate
                    || inspect(&parent_node.file, parent_components.to_vec())?
                        != parent_node.candidate
                {
                    return Err(LinuxFolderSourceError::Changed);
                }
                let child = child_open(
                    &parent,
                    components.last().ok_or(LinuxFolderSourceError::Changed)?,
                )?;
                if inspect(&parent, parent_components.to_vec())? != parent_node.candidate {
                    return Err(LinuxFolderSourceError::Changed);
                }
                child
            };
            let current = inspect(&resolved, components.clone())?;
            let held = inspect(&node.file, components.clone())?;
            if !self.plan.matches_observation(index, &current)
                || !self.plan.matches_observation(index, &held)
            {
                return Err(LinuxFolderSourceError::Changed);
            }
            if current.kind == LocalFolderUploadKind::Directory {
                let mut expected = self
                    .plan
                    .entries()
                    .iter()
                    .filter(|child| {
                        child.components.len() == components.len() + 1
                            && child.components.starts_with(components)
                    })
                    .map(|child| {
                        child
                            .components
                            .last()
                            .expect("explicit nonempty child")
                            .clone()
                    })
                    .collect::<Vec<_>>();
                expected.sort();
                let actual = directory_names(&resolved, expected.len(), cancelled, deadline)
                    .map_err(|error| match error {
                        LinuxFolderSourceError::Plan(FolderUploadPlanError::Limit) => {
                            LinuxFolderSourceError::Changed
                        }
                        other => other,
                    })?;
                if actual != expected
                    || inspect(&resolved, components.clone())? != node.candidate
                    || inspect(&node.file, components.clone())? != node.candidate
                {
                    return Err(LinuxFolderSourceError::Changed);
                }
            }
        }
        check(cancelled, deadline)?;
        // Reobserve the absolute path and held original once again after
        // checking the entire tree. A rename-and-restore between observations
        // is not ruled out; later data staging must recheck too.
        let final_root = open_root(&self.root)?;
        if inspect(&final_root, root.components.clone())? != *root
            || inspect(&self.pinned[0].file, root.components.clone())? != *root
        {
            return Err(LinuxFolderSourceError::Changed);
        }
        check(cancelled, deadline)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::{ffi::OsStringExt, fs::symlink},
    };

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let make = |temp: tempfile::TempDir| {
            let root = temp.path().join("Project");
            fs::create_dir(&root).unwrap();
            (temp, root)
        };
        let (temp, root) = make(tempfile::tempdir().unwrap());
        match open_root(&root) {
            Ok(_) => (temp, root),
            Err(LinuxFolderSourceError::UnsupportedFilesystem) => {
                drop(temp);
                // CI containers can mount /tmp on overlayfs. Keep the
                // production allowlist strict; use known local tmpfs instead.
                let (temp, root) = make(
                    tempfile::tempdir_in("/dev/shm").expect("no supported local test filesystem"),
                );
                open_root(&root).expect("unsupported local fixture filesystem/kernel");
                (temp, root)
            }
            Err(error) => panic!("unsupported local fixture source: {error:?}"),
        }
    }

    #[test]
    fn linux_folder_upload_collects_exact_nested_metadata_and_keeps_empty_folder() {
        let (_temp, root) = fixture();
        fs::create_dir(root.join("Empty")).unwrap();
        fs::create_dir(root.join("Nested")).unwrap();
        fs::write(root.join("Nested").join("Report"), b"synthetic").unwrap();
        let cancelled = AtomicBool::new(false);
        let source = LinuxFolderUploadSource::collect(&root, &cancelled).unwrap();
        assert_eq!(
            (
                source.plan().directory_count(),
                source.plan().file_count(),
                source.plan().total_bytes()
            ),
            (3, 1, 9)
        );
        assert_eq!(
            source
                .plan()
                .entries()
                .iter()
                .map(|entry| entry.components.join("/"))
                .collect::<Vec<_>>(),
            [
                "Project",
                "Project/Empty",
                "Project/Nested",
                "Project/Nested/Report"
            ]
        );
        source.revalidate(&cancelled).unwrap();
        assert_eq!(
            source.revalidate_until(&cancelled, Instant::now()),
            Err(LinuxFolderSourceError::TimedOut)
        );
        assert!(!format!("{source:?}").contains(root.to_str().unwrap()));
    }

    #[test]
    fn linux_folder_upload_refuses_symlink_root_child_and_ancestor() {
        let (temp, root) = fixture();
        fs::write(temp.path().join("outside"), b"not selected").unwrap();
        fs::create_dir(temp.path().join("outside-dir")).unwrap();
        fs::create_dir(temp.path().join("outside-dir").join("Inside")).unwrap();
        symlink(&root, temp.path().join("Alias")).unwrap();
        symlink(
            temp.path().join("outside-dir"),
            temp.path().join("Ancestor"),
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        assert!(LinuxFolderUploadSource::collect(&temp.path().join("Alias"), &cancel).is_err());
        assert!(
            LinuxFolderUploadSource::collect(&temp.path().join("Ancestor").join("Inside"), &cancel)
                .is_err()
        );
        symlink(temp.path().join("outside"), root.join("Link")).unwrap();
        assert!(LinuxFolderUploadSource::collect(&root, &cancel).is_err());
    }

    #[test]
    fn linux_folder_upload_refuses_hardlinks_fifo_hidden_and_nonutf8() {
        let (temp, root) = fixture();
        let outside = temp.path().join("outside");
        fs::write(&outside, b"outside").unwrap();
        fs::hard_link(&outside, root.join("Hard")).unwrap();
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            LinuxFolderUploadSource::collect(&root, &cancelled).unwrap_err(),
            LinuxFolderSourceError::Plan(FolderUploadPlanError::UnsupportedSource)
        );
        fs::remove_file(root.join("Hard")).unwrap();
        let fifo = CString::new(root.join("Fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: fixture path is inside the disposable test directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(
            LinuxFolderUploadSource::collect(&root, &cancelled).unwrap_err(),
            LinuxFolderSourceError::Plan(FolderUploadPlanError::UnsupportedSource)
        );
        fs::remove_file(root.join("Fifo")).unwrap();
        fs::write(root.join(".Hidden"), b"hidden").unwrap();
        assert!(LinuxFolderUploadSource::collect(&root, &cancelled).is_err());
        fs::remove_file(root.join(".Hidden")).unwrap();
        let invalid = std::ffi::OsString::from_vec(vec![0xff]);
        fs::write(root.join(invalid), b"invalid").unwrap();
        assert!(LinuxFolderUploadSource::collect(&root, &cancelled).is_err());
    }

    #[test]
    fn linux_folder_upload_revalidation_refuses_root_replacement_and_changed_tree() {
        let (temp, root) = fixture();
        fs::create_dir(root.join("Nested")).unwrap();
        fs::write(root.join("Nested").join("File"), b"original").unwrap();
        let cancel = AtomicBool::new(false);
        let source = LinuxFolderUploadSource::collect(&root, &cancel).unwrap();
        fs::write(root.join("Nested").join("File"), b"changed and longer").unwrap();
        assert!(source.revalidate(&cancel).is_err());
        let source = LinuxFolderUploadSource::collect(&root, &cancel).unwrap();
        fs::write(root.join("New"), b"new").unwrap();
        assert!(source.revalidate(&cancel).is_err());
        let source = LinuxFolderUploadSource::collect(&root, &cancel).unwrap();
        fs::rename(&root, temp.path().join("Moved")).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(source.revalidate(&cancel).is_err());
    }

    #[test]
    fn linux_folder_upload_refuses_unsafe_root_and_scan_limits() {
        let (_temp, root) = fixture();
        let cancelled = AtomicBool::new(false);
        assert!(LinuxFolderUploadSource::collect(Path::new("/"), &cancelled).is_err());
        assert!(
            LinuxFolderUploadSource::collect(&root.join("..").join("Project"), &cancelled).is_err()
        );
        assert!(LinuxFolderUploadSource::collect(Path::new("/proc"), &cancelled).is_err());
        for index in 0..MAX_FOLDER_UPLOAD_NODES {
            fs::create_dir(root.join(format!("Directory{index}"))).unwrap();
        }
        assert_eq!(
            LinuxFolderUploadSource::collect(&root, &cancelled).unwrap_err(),
            LinuxFolderSourceError::Plan(FolderUploadPlanError::Limit)
        );
    }

    #[test]
    fn linux_folder_upload_revalidation_refuses_same_size_new_inode() {
        let (temp, root) = fixture();
        let path = root.join("File");
        fs::write(&path, b"first").unwrap();
        let cancel = AtomicBool::new(false);
        let source = LinuxFolderUploadSource::collect(&root, &cancel).unwrap();
        fs::rename(&path, temp.path().join("Old")).unwrap();
        fs::write(&path, b"other").unwrap();
        assert!(source.revalidate(&cancel).is_err());
    }

    #[test]
    fn linux_folder_upload_revalidation_refuses_intermediate_symlink_swap_and_cancel() {
        let (temp, root) = fixture();
        fs::create_dir(root.join("Nested")).unwrap();
        fs::write(root.join("Nested").join("File"), b"original").unwrap();
        fs::create_dir(temp.path().join("Other")).unwrap();
        fs::write(temp.path().join("Other").join("File"), b"outside").unwrap();
        let cancel = AtomicBool::new(false);
        let source = LinuxFolderUploadSource::collect(&root, &cancel).unwrap();
        fs::rename(root.join("Nested"), temp.path().join("Moved")).unwrap();
        symlink(temp.path().join("Other"), root.join("Nested")).unwrap();
        assert!(source.revalidate(&cancel).is_err());
        cancel.store(true, Ordering::Release);
        assert_eq!(
            source.revalidate(&cancel),
            Err(LinuxFolderSourceError::Stopped)
        );
        assert_eq!(
            LinuxFolderUploadSource::collect(&root, &cancel).unwrap_err(),
            LinuxFolderSourceError::Stopped
        );
    }
}
