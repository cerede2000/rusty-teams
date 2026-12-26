//! Linux-only post-confirmation byte staging. No remote operation.
//!
//! The metadata source retains its exact O_PATH descriptors. A readable
//! descriptor is obtained only by intentionally reopening that held regular
//! file through the process's verified kernel procfs fd directory. No source
//! path is opened for data, and there is no fallback. All approved bytes are
//! staged in bounded private memory before a future caller may write remotely.
//! This is an observed set of bytes, not an atomic local filesystem snapshot.

use std::{
    ffi::CString,
    fmt,
    fs::File,
    io::{self, Read},
    os::fd::{AsRawFd, FromRawFd},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};

use super::{
    CHILD_RESOLVE, LinuxFolderSourceError, LinuxFolderUploadSource, ROOT_RESOLVE, Result, check,
    child_open, inspect, open_root, openat2,
};
use crate::folder_upload_plan::{
    FolderUploadPlanError, LocalFolderUploadKind, LocalFolderUploadPlan,
    MAX_FOLDER_UPLOAD_FILE_BYTES, MAX_FOLDER_UPLOAD_TOTAL_BYTES,
};

const STAGE_DEADLINE: Duration = Duration::from_secs(120);
const PROC_SUPER_MAGIC: u64 = 0x9fa0;
const READ_CHUNK: usize = 64 * 1024;

fn verify_proc(file: &File) -> Result<()> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the live descriptor and statfs output buffer are valid.
    if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(LinuxFolderSourceError::Unavailable);
    }
    // SAFETY: statfs returned success and initialized the output.
    if unsafe { stat.assume_init() }.f_type as u64 != PROC_SUPER_MAGIC {
        return Err(LinuxFolderSourceError::UnsupportedFilesystem);
    }
    Ok(())
}

fn proc_fd_directory() -> Result<File> {
    let proc = openat2(
        libc::AT_FDCWD,
        c"/proc",
        libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        ROOT_RESOLVE,
    )?;
    verify_proc(&proc)?;
    // The kernel resolves /proc/self in the procfs PID namespace; it need
    // not equal getpid() in a different namespace. Read only this fixed
    // kernel magic link, accept its bounded numeric PID, then open its
    // fd directory relative to the already pinned actual procfs root.
    let mut pid = [0u8; 32];
    // SAFETY: live proc directory, fixed NUL-terminated name, valid bounded
    // output buffer; readlinkat returns the exact written bytes (no NUL).
    let size = unsafe {
        libc::readlinkat(
            proc.as_raw_fd(),
            c"self".as_ptr(),
            pid.as_mut_ptr().cast(),
            pid.len(),
        )
    };
    if size <= 0 || size as usize >= pid.len() {
        return Err(LinuxFolderSourceError::Unavailable);
    }
    let pid = &pid[..size as usize];
    if pid[0] == b'0' || !pid.iter().all(u8::is_ascii_digit) {
        return Err(LinuxFolderSourceError::UnsafePath);
    }
    let pid = std::str::from_utf8(pid).map_err(|_| LinuxFolderSourceError::UnsafePath)?;
    let relative =
        CString::new(format!("{pid}/fd")).map_err(|_| LinuxFolderSourceError::UnsafePath)?;
    let fd_dir = openat2(
        proc.as_raw_fd(),
        &relative,
        libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        CHILD_RESOLVE,
    )?;
    verify_proc(&fd_dir)?;
    Ok(fd_dir)
}

fn reopen_pinned_regular(proc_fd: &File, pinned: &File) -> Result<File> {
    verify_proc(proc_fd)?;
    // The descriptor remains owned by the source throughout the reopen.
    // The only deliberate magic-link dereference is its decimal fd number
    // inside the previously verified own-process procfs fd directory.
    if !pinned
        .metadata()
        .map_err(|_| LinuxFolderSourceError::Unavailable)?
        .is_file()
    {
        return Err(FolderUploadPlanError::UnsupportedSource.into());
    }
    let name = CString::new(pinned.as_raw_fd().to_string())
        .map_err(|_| LinuxFolderSourceError::UnsafePath)?;
    // SAFETY: proc_fd is live, name is our own retained descriptor number,
    // openat has no creation flags, and the final link is intentionally the
    // kernel's procfs magic link. No arbitrary path or fallback is used.
    let fd = unsafe {
        libc::openat(
            proc_fd.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY,
        )
    };
    if fd < 0 {
        return Err(LinuxFolderSourceError::Unavailable);
    }
    // SAFETY: successful openat returns a new owned fd.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn read_exact_bounded(
    reader: &mut impl Read,
    expected: u64,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<Vec<u8>> {
    if expected == 0 {
        return Err(FolderUploadPlanError::EmptyFileUnsupported.into());
    }
    if expected > MAX_FOLDER_UPLOAD_FILE_BYTES {
        return Err(FolderUploadPlanError::Limit.into());
    }
    let expected = usize::try_from(expected).map_err(|_| FolderUploadPlanError::Limit)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(expected)
        .map_err(|_| FolderUploadPlanError::Limit)?;
    let mut buffer = [0u8; READ_CHUNK];
    while bytes.len() < expected {
        check(cancelled, deadline)?;
        let wanted = (expected - bytes.len()).min(buffer.len());
        let read = match reader.read(&mut buffer[..wanted]) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(LinuxFolderSourceError::Unavailable),
        };
        check(cancelled, deadline)?;
        if read == 0 || read > wanted {
            return Err(LinuxFolderSourceError::Changed);
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    // Require a true EOF, not silently truncated content from a growing
    // file. The single extra byte, if any, is discarded along with the stage.
    loop {
        check(cancelled, deadline)?;
        match reader.read(&mut buffer[..1]) {
            Ok(0) => break,
            Ok(_) => return Err(LinuxFolderSourceError::Changed),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(LinuxFolderSourceError::Unavailable),
        }
    }
    check(cancelled, deadline)?;
    Ok(bytes)
}

struct StagedFile {
    bytes: Vec<u8>,
    sha256: [u8; 32],
}

/// A bounded in-memory source, with one entry per approved plan index, only
/// constructed after the complete observed source has been staged and
/// rechecked. Never logs contents, hashes, local paths or descriptors. No
/// remote writes are performed. The source handles remain owned so the
/// eventual caller can revalidate again before its first remote create.
pub struct StagedLinuxFolderUpload {
    source: LinuxFolderUploadSource,
    files: Vec<Option<StagedFile>>,
}

impl fmt::Debug for StagedLinuxFolderUpload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StagedLinuxFolderUpload")
            .field("plan", &self.source.plan())
            .finish()
    }
}

impl StagedLinuxFolderUpload {
    pub fn plan(&self) -> &LocalFolderUploadPlan {
        self.source.plan()
    }
    pub fn file_bytes(&self, index: usize) -> Option<&[u8]> {
        self.files
            .get(index)
            .and_then(Option::as_ref)
            .map(|file| file.bytes.as_slice())
    }
    pub fn file_sha256(&self, index: usize) -> Option<[u8; 32]> {
        self.files
            .get(index)
            .and_then(Option::as_ref)
            .map(|file| file.sha256)
    }
    pub fn revalidate_source(&self, cancelled: &AtomicBool) -> Result<()> {
        self.source.revalidate(cancelled)
    }
}

impl LinuxFolderUploadSource {
    // Targeted exact ancestor verification before and after each data read.
    // Re-open the physical root and every single child from its verified
    // parent; require each currently resolved and retained descriptor to
    // match the complete recorded identity. Full child memberships are
    // revalidated separately before and after the entire bounded stage.
    fn revalidate_file_path(
        &self,
        index: usize,
        cancelled: &AtomicBool,
        deadline: Instant,
    ) -> Result<()> {
        check(cancelled, deadline)?;
        let node = self
            .pinned
            .get(index)
            .ok_or(LinuxFolderSourceError::Changed)?;
        let components = &node.candidate.components;
        let mut current = open_root(&self.root)?;
        for length in 1..=components.len() {
            check(cancelled, deadline)?;
            if length > 1 {
                current = child_open(&current, &components[length - 1])?;
            }
            let prefix = &components[..length];
            let expected = self
                .pinned
                .iter()
                .find(|node| node.candidate.components.as_slice() == prefix)
                .ok_or(LinuxFolderSourceError::Changed)?;
            if inspect(&current, prefix.to_vec())? != expected.candidate
                || inspect(&expected.file, prefix.to_vec())? != expected.candidate
            {
                return Err(LinuxFolderSourceError::Changed);
            }
        }
        check(cancelled, deadline)
    }

    /// The future caller must obtain explicit current consent for this
    /// immutable plan and maintain org/session cancellation. This method
    /// consumes the source once and returns only a complete bounded stage.
    /// No ordinary byte is opened or read by the earlier collect operation.
    pub fn stage_after_confirmation(
        self,
        cancelled: &AtomicBool,
    ) -> Result<StagedLinuxFolderUpload> {
        let deadline = Instant::now() + STAGE_DEADLINE;
        self.revalidate_until(cancelled, deadline)?;
        let proc_fd = if self.plan.file_count() > 0 {
            Some(proc_fd_directory()?)
        } else {
            None
        };
        let mut files = Vec::new();
        files
            .try_reserve_exact(self.pinned.len())
            .map_err(|_| FolderUploadPlanError::Limit)?;
        let mut total = 0u64;
        for (index, node) in self.pinned.iter().enumerate() {
            check(cancelled, deadline)?;
            let LocalFolderUploadKind::RegularFile { size, .. } = node.candidate.kind else {
                files.push(None);
                continue;
            };
            let proc_fd = proc_fd
                .as_ref()
                .ok_or(LinuxFolderSourceError::Unavailable)?;
            total = total
                .checked_add(size)
                .filter(|sum| *sum <= MAX_FOLDER_UPLOAD_TOTAL_BYTES)
                .ok_or(FolderUploadPlanError::Limit)?;
            self.revalidate_file_path(index, cancelled, deadline)?;
            let mut reader = reopen_pinned_regular(proc_fd, &node.file)?;
            // Ordinary file, exact complete original metadata, no bytes
            // until the readable descriptor has proven this identity.
            if inspect(&reader, node.candidate.components.clone())? != node.candidate {
                return Err(LinuxFolderSourceError::Changed);
            }
            let bytes = read_exact_bounded(&mut reader, size, cancelled, deadline)?;
            if inspect(&reader, node.candidate.components.clone())? != node.candidate {
                return Err(LinuxFolderSourceError::Changed);
            }
            self.revalidate_file_path(index, cancelled, deadline)?;
            let sha256 = Sha256::digest(&bytes).into();
            files.push(Some(StagedFile { bytes, sha256 }));
        }
        if total != self.plan.total_bytes() {
            return Err(LinuxFolderSourceError::Changed);
        }
        self.revalidate_until(cancelled, deadline)?;
        check(cancelled, deadline)?;
        Ok(StagedLinuxFolderUpload {
            source: self,
            files,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Cursor, path::PathBuf, sync::atomic::Ordering};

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
    fn linux_folder_upload_stage_reopens_only_pinned_regular_files_and_hashes_exact_bytes() {
        let (_temp, root) = fixture();
        fs::create_dir(root.join("Empty")).unwrap();
        fs::create_dir(root.join("Nested")).unwrap();
        fs::write(root.join("Nested").join("Report"), b"synthetic").unwrap();
        fs::write(root.join("File"), b"payload").unwrap();
        let cancel = AtomicBool::new(false);
        let source = LinuxFolderUploadSource::collect(&root, &cancel).unwrap();
        let stage = source.stage_after_confirmation(&cancel).unwrap();
        assert_eq!(
            (stage.plan().file_count(), stage.plan().total_bytes()),
            (2, 16)
        );
        for (index, node) in stage.plan().entries().iter().enumerate() {
            match node.components.last().unwrap().as_str() {
                "Report" => {
                    assert_eq!(stage.file_bytes(index), Some(b"synthetic".as_slice()));
                    assert_eq!(
                        stage.file_sha256(index),
                        Some(Sha256::digest(b"synthetic").into())
                    );
                }
                "File" => {
                    assert_eq!(stage.file_bytes(index), Some(b"payload".as_slice()));
                    assert_eq!(
                        stage.file_sha256(index),
                        Some(Sha256::digest(b"payload").into())
                    );
                }
                _ => {
                    assert!(stage.file_bytes(index).is_none());
                    assert!(stage.file_sha256(index).is_none());
                }
            }
        }
        stage.revalidate_source(&cancel).unwrap();
        assert!(!format!("{stage:?}").contains("synthetic"));
        assert!(!format!("{stage:?}").contains(root.to_str().unwrap()));
    }

    #[test]
    fn linux_folder_upload_stage_refuses_changed_replaced_hardlinked_and_cancelled_sources() {
        let (temp, root) = fixture();
        let file = root.join("File");
        fs::write(&file, b"first").unwrap();
        let cancel = AtomicBool::new(false);
        let source = LinuxFolderUploadSource::collect(&root, &cancel).unwrap();
        fs::rename(&file, temp.path().join("old")).unwrap();
        fs::write(&file, b"other").unwrap();
        assert!(source.stage_after_confirmation(&cancel).is_err());
        let source = LinuxFolderUploadSource::collect(&root, &cancel).unwrap();
        fs::hard_link(&file, temp.path().join("outside-link")).unwrap();
        assert!(source.stage_after_confirmation(&cancel).is_err());
        fs::remove_file(temp.path().join("outside-link")).unwrap();
        let source = LinuxFolderUploadSource::collect(&root, &cancel).unwrap();
        fs::write(&file, b"larger content").unwrap();
        assert!(source.stage_after_confirmation(&cancel).is_err());
        let source = LinuxFolderUploadSource::collect(&root, &cancel).unwrap();
        cancel.store(true, Ordering::Release);
        assert_eq!(
            source.stage_after_confirmation(&cancel).unwrap_err(),
            LinuxFolderSourceError::Stopped
        );
    }

    #[test]
    fn linux_folder_upload_stage_bounded_reader_rejects_short_excess_and_stops() {
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        assert_eq!(
            read_exact_bounded(&mut Cursor::new(b"abc"), 3, &cancel, deadline).unwrap(),
            b"abc"
        );
        assert_eq!(
            read_exact_bounded(&mut Cursor::new(b"ab"), 3, &cancel, deadline).unwrap_err(),
            LinuxFolderSourceError::Changed
        );
        assert_eq!(
            read_exact_bounded(&mut Cursor::new(b"abcd"), 3, &cancel, deadline).unwrap_err(),
            LinuxFolderSourceError::Changed
        );
        assert_eq!(
            read_exact_bounded(
                &mut Cursor::new(b"abc"),
                MAX_FOLDER_UPLOAD_FILE_BYTES + 1,
                &cancel,
                deadline
            )
            .unwrap_err(),
            LinuxFolderSourceError::Plan(FolderUploadPlanError::Limit)
        );
        struct CancelReader<'a> {
            cancel: &'a AtomicBool,
        }
        impl Read for CancelReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                buf[0] = 1;
                self.cancel.store(true, Ordering::Release);
                Ok(1)
            }
        }
        assert_eq!(
            read_exact_bounded(&mut CancelReader { cancel: &cancel }, 3, &cancel, deadline)
                .unwrap_err(),
            LinuxFolderSourceError::Stopped
        );
    }
}
