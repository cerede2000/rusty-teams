use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use session::{Method, Request, Scope, Session};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::client::Graph;
use crate::error::{Error, Result};
use crate::outgoing::FileReference;
use crate::people::decode_binary;
use crate::urls;

pub(crate) const FILES_SCOPE: &str = "Files.ReadWrite";
const CHUNK_UNIT_BYTES: u64 = 327_680;
pub const UPLOAD_CHUNK_BYTES: u64 = 4 * CHUNK_UNIT_BYTES;
pub const DOWNLOAD_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CHUNK_RETRIES: usize = 3;
const MAX_NAME_ATTEMPTS: usize = 50;

type LibraryUploadGuard<'a> = Option<(&'a AtomicBool, (u64, u64))>;

fn library_upload_current(session: &Session, guard: LibraryUploadGuard<'_>) -> bool {
    guard.is_none_or(|(cancelled, key)| {
        !cancelled.load(Ordering::Acquire) && !session.is_revoked() && session.cache_key() == key
    })
}

/// Race the exact original workflow guard against each asynchronous token,
/// name observation and request. Once a write might be dispatched, losing
/// its observation is unconfirmed; never start the next fragment or replay.
async fn library_upload_wait<T>(
    session: &Session,
    guard: LibraryUploadGuard<'_>,
    uncertain: bool,
    future: impl Future<Output = T>,
) -> Result<T> {
    let error = || {
        if uncertain {
            Error::LibraryUploadUnconfirmed
        } else {
            Error::LibraryItemChanged
        }
    };
    if !library_upload_current(session, guard) {
        return Err(error());
    }
    let output = if guard.is_some() {
        tokio::select! {
            biased;
            _ = async { while library_upload_current(session, guard) { tokio::time::sleep(Duration::from_millis(50)).await; } } => return Err(error()),
            value = future => value,
        }
    } else {
        future.await
    };
    if !library_upload_current(session, guard) {
        return Err(error());
    }
    Ok(output)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveFolder {
    pub drive_id: String,
    pub item_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadDestination {
    ChatFiles,
    Folder(DriveFolder),
}

/// A library upload must not silently change its destination name or replace an
/// existing item. Copy is allowed only after the caller has chosen it explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryUploadChoice {
    Create,
    UploadCopy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedFile {
    pub name: String,
    pub size: u64,
    pub download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedFile {
    pub drive_id: String,
    pub item_id: String,
    pub name: String,
    pub web_url: String,
    pub web_dav_url: Option<String>,
    pub etag: String,
    /// Stored in the home tenant's OneDrive while a guest org is open.
    #[serde(default)]
    pub home_drive: bool,
}

/// Who gets access to a shared file. A file in the home drive of a guest org takes emails,
/// because the guest org's user ids do not exist in the home tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recipient {
    ObjectId(String),
    Email(String),
}

impl UploadedFile {
    pub fn reference(&self) -> Option<FileReference> {
        Some(FileReference {
            attachment_id: etag_guid(&self.etag)?,
            content_url: self
                .web_dav_url
                .clone()
                .unwrap_or_else(|| self.web_url.clone()),
            name: self.name.clone(),
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveItem {
    id: String,
    name: String,
    #[serde(default)]
    web_url: String,
    web_dav_url: Option<String>,
    #[serde(default)]
    e_tag: String,
    parent_reference: Option<ParentReference>,
}

#[derive(Debug, Deserialize)]
struct SharedItem {
    name: String,
    size: Option<u64>,
    #[serde(default, rename = "@microsoft.graph.downloadUrl")]
    download_url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ParentReference {
    drive_id: Option<String>,
}

impl DriveItem {
    fn drive_id(&self) -> Option<String> {
        self.parent_reference.as_ref()?.drive_id.clone()
    }
}

fn shared_file(body: serde_json::Value) -> Result<SharedFile> {
    let item: SharedItem = serde_json::from_value(body)?;
    let download_url = item
        .download_url
        .filter(|url| !url.is_empty())
        .ok_or_else(|| Error::Download("the file has no download link".into()))?;
    let size = item
        .size
        .ok_or_else(|| Error::Download("size unknown".into()))?;
    Ok(SharedFile {
        name: item.name,
        size,
        download_url,
    })
}

/// `"{GUID},3"` becomes `GUID`.
pub fn etag_guid(etag: &str) -> Option<String> {
    let start = etag.find('{')? + 1;
    let length = etag[start..].find('}')?;
    let guid = &etag[start..start + length];
    (!guid.is_empty()).then(|| guid.to_owned())
}

/// Inclusive range of the chunk that starts at `start`; a multiple of 320 KiB long except at the end.
pub fn chunk_range_at(start: u64, total: u64) -> (u64, u64) {
    (start, (start + UPLOAD_CHUNK_BYTES).min(total) - 1)
}

pub fn chunk_ranges(total: u64) -> Vec<(u64, u64)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < total {
        let range = chunk_range_at(start, total);
        start = range.1 + 1;
        ranges.push(range);
    }
    ranges
}

/// The `u!` sharing token for a file URL: base64url without padding.
pub fn share_id(url: &str) -> String {
    format!("u!{}", URL_SAFE_NO_PAD.encode(url))
}

/// A download link opens the file without a sign-in, so an error only names its host.
fn without_download_link(error: session::Error) -> session::Error {
    match error {
        session::Error::Api {
            status,
            url,
            message,
            body,
        } => session::Error::Api {
            status,
            url: url
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .splitn(4, '/')
                .take(3)
                .collect::<Vec<_>>()
                .join("/"),
            message,
            body,
        },
        other => other,
    }
}

/// Inclusive ranges of at most `chunk` bytes that cover `total` bytes.
pub fn download_ranges(total: u64, chunk: u64) -> Vec<(u64, u64)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < total {
        let end = (start + chunk).min(total) - 1;
        ranges.push((start, end));
        start = end + 1;
    }
    ranges
}

fn range_header(start: u64, end: Option<u64>) -> String {
    match end {
        Some(end) => format!("bytes={start}-{end}"),
        None => format!("bytes={start}-"),
    }
}

/// First byte the server still wants, from `nextExpectedRanges` (`["1310720-"]`).
pub fn next_expected_start(body: &Value) -> Option<u64> {
    let range = body
        .get("nextExpectedRanges")?
        .as_array()?
        .first()?
        .as_str()?;
    range.split('-').next()?.parse().ok()
}

struct SessionGuard {
    session: Session,
    url: String,
    armed: bool,
    strict: bool,
}

impl SessionGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let session = self.session.clone();
        let request = Request {
            method: Method::Delete,
            anonymous: true,
            no_redirects: self.strict,
            no_retry: self.strict,
            ..Request::get(std::mem::take(&mut self.url))
        };
        runtime.spawn(async move {
            let _ = session.send(request, &Scope::graph(FILES_SCOPE)).await;
        });
    }
}

pub fn content_range(start: u64, end: u64, total: u64) -> String {
    format!("bytes {start}-{end}/{total}")
}

pub fn percent_done(sent: u64, total: u64) -> u8 {
    if total == 0 {
        return 100;
    }
    (sent.min(total) * 100 / total) as u8
}

pub fn numbered_name(file_name: &str, number: usize) -> String {
    if number == 0 {
        return file_name.to_owned();
    }
    match file_name.rfind('.') {
        Some(dot) if dot > 0 => format!("{} {number}{}", &file_name[..dot], &file_name[dot..]),
        _ => format!("{file_name} {number}"),
    }
}

fn validate_library_upload_name(name: &str) -> Result<()> {
    if name.trim().is_empty()
        || matches!(name, "." | "..")
        || name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_control())
    {
        return Err(Error::Upload("invalid library file name".into()));
    }
    Ok(())
}

fn library_upload_url(raw: &str) -> Option<String> {
    session::trusted_url::library_upload_session_url(raw)
}

fn confirmed_library_upload(
    status: u16,
    body: Value,
    destination: &UploadDestination,
    name: &str,
    total: u64,
) -> Result<UploadedFile> {
    let UploadDestination::Folder(folder) = destination else {
        return Err(Error::LibraryUploadUnconfirmed);
    };
    // A strict create must return a newly-created file at the chosen destination.
    // 200 can denote a replacement; never claim it as a new document.
    if status != 201
        || body["name"].as_str() != Some(name)
        || body["parentReference"]["driveId"].as_str() != Some(folder.drive_id.as_str())
        || body["parentReference"]["id"].as_str() != Some(folder.item_id.as_str())
        || !body["file"].is_object()
        || body["size"].as_u64() != Some(total)
        || !body["id"]
            .as_str()
            .is_some_and(|id| !id.is_empty() && id != folder.item_id)
    {
        return Err(Error::LibraryUploadUnconfirmed);
    }
    finished_item(body).map_err(|_| Error::LibraryUploadUnconfirmed)
}

fn library_name_conflict(error: &session::Error) -> bool {
    matches!(
        error,
        session::Error::Api {
            status: 409 | 412,
            ..
        }
    )
}

impl Graph {
    /// conflictBehavior=rename was not honored on upload sessions: a same-named upload replaced the file.
    async fn free_name(
        &self,
        session: &Session,
        destination: &UploadDestination,
        file_name: &str,
        start: usize,
    ) -> Result<String> {
        for number in start..MAX_NAME_ATTEMPTS {
            let candidate = numbered_name(file_name, number);
            let url = match destination {
                UploadDestination::ChatFiles => urls::chat_files_item(&candidate),
                UploadDestination::Folder(folder) => {
                    urls::folder_item(&folder.drive_id, &folder.item_id, &candidate)
                }
            };
            match session
                .request(Method::Get, &url, &Scope::graph(FILES_SCOPE), None)
                .await
            {
                Ok(_) => continue,
                Err(session::Error::Api { status: 404, .. }) => return Ok(candidate),
                Err(error) => return Err(error.into()),
            }
        }
        Err(Error::Upload(format!("no free name for {file_name}")))
    }

    pub async fn channel_files_folder(
        &self,
        team_id: &str,
        channel_id: &str,
    ) -> Result<DriveFolder> {
        let answer = self
            .session()
            .request(
                Method::Get,
                &urls::channel_files_folder(team_id, channel_id),
                &Scope::graph(FILES_SCOPE),
                None,
            )
            .await?;
        let item: DriveItem = serde_json::from_value(answer.body)?;
        let drive_id = item
            .drive_id()
            .ok_or_else(|| Error::Upload("the channel folder has no drive".into()))?;
        Ok(DriveFolder {
            drive_id,
            item_id: item.id,
        })
    }

    pub async fn upload_file(
        &self,
        destination: &UploadDestination,
        file_name: &str,
        bytes: &[u8],
        progress: &(dyn Fn(u8) + Send + Sync),
    ) -> Result<UploadedFile> {
        if bytes.is_empty() {
            return Err(Error::EmptyUpload);
        }
        let home_drive =
            matches!(destination, UploadDestination::ChatFiles) && self.has_home_drive();
        let session = self.drive_session(home_drive)?;
        let shown_name = file_name;
        let file_name = self.free_name(session, destination, file_name, 0).await?;
        self.upload_named_file(
            destination,
            &file_name,
            Some(shown_name),
            bytes,
            progress,
            None,
        )
        .await
    }

    /// Check only the chosen folder/name. A folder with the same name is also a conflict.
    pub async fn library_name_taken(&self, folder: &DriveFolder, file_name: &str) -> Result<bool> {
        validate_library_upload_name(file_name)?;
        let url = urls::folder_item(&folder.drive_id, &folder.item_id, file_name);
        match self
            .session()
            .send(
                Request {
                    no_redirects: true,
                    no_retry: true,
                    ..Request::get(url)
                },
                &Scope::graph(FILES_SCOPE),
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(session::Error::Api { status: 404, .. }) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn upload_library_file(
        &self,
        folder: &DriveFolder,
        file_name: &str,
        choice: LibraryUploadChoice,
        bytes: &[u8],
        progress: &(dyn Fn(u8) + Send + Sync),
    ) -> Result<UploadedFile> {
        self.upload_library_file_inner(folder, file_name, choice, bytes, progress, None)
            .await
    }

    pub async fn upload_library_file_guarded(
        &self,
        folder: &DriveFolder,
        file_name: &str,
        choice: LibraryUploadChoice,
        bytes: &[u8],
        progress: &(dyn Fn(u8) + Send + Sync),
        expected_key: (u64, u64),
        cancelled: &AtomicBool,
    ) -> Result<UploadedFile> {
        self.upload_library_file_inner(
            folder,
            file_name,
            choice,
            bytes,
            progress,
            Some((cancelled, expected_key)),
        )
        .await
    }

    async fn upload_library_file_inner(
        &self,
        folder: &DriveFolder,
        file_name: &str,
        choice: LibraryUploadChoice,
        bytes: &[u8],
        progress: &(dyn Fn(u8) + Send + Sync),
        guard: LibraryUploadGuard<'_>,
    ) -> Result<UploadedFile> {
        validate_library_upload_name(file_name)?;
        if bytes.is_empty() {
            return Err(Error::EmptyUpload);
        }
        let destination = UploadDestination::Folder(folder.clone());
        let chosen = match choice {
            LibraryUploadChoice::Create => {
                if library_upload_wait(
                    self.session(),
                    guard,
                    false,
                    self.library_name_taken(folder, file_name),
                )
                .await??
                {
                    return Err(Error::LibraryNameConflict);
                }
                file_name.to_owned()
            }
            // Even if the original disappeared after the prompt, do not turn an explicit
            // copy into a write to that original name.
            LibraryUploadChoice::UploadCopy => {
                let mut free = None;
                for number in 1..MAX_NAME_ATTEMPTS {
                    let candidate = numbered_name(file_name, number);
                    if !library_upload_wait(
                        self.session(),
                        guard,
                        false,
                        self.library_name_taken(folder, &candidate),
                    )
                    .await??
                    {
                        free = Some(candidate);
                        break;
                    }
                }
                free.ok_or(Error::LibraryNameConflict)?
            }
        };
        // Same existing upload session transport; conflictBehavior=fail remains mandatory.
        // No "replace" path until an atomic conditional final commit is verified.
        self.upload_named_file(&destination, &chosen, None, bytes, progress, guard)
            .await
    }

    async fn upload_named_file(
        &self,
        destination: &UploadDestination,
        file_name: &str,
        shown_name: Option<&str>,
        bytes: &[u8],
        progress: &(dyn Fn(u8) + Send + Sync),
        workflow_guard: LibraryUploadGuard<'_>,
    ) -> Result<UploadedFile> {
        // Legacy attachment uploads preserve the shown name. The new library-only
        // flow returns the actual new name and stops immediately on permanent refusal.
        let strict_create = shown_name.is_none();
        let home_drive =
            matches!(destination, UploadDestination::ChatFiles) && self.has_home_drive();
        let session = self.drive_session(home_drive)?;
        let scope = Scope::graph(FILES_SCOPE);
        let session_url = match destination {
            UploadDestination::ChatFiles => urls::chat_files_upload_session(file_name),
            UploadDestination::Folder(folder) => {
                urls::folder_upload_session(&folder.drive_id, &folder.item_id, file_name)
            }
        };
        let created = library_upload_wait(
            session,
            workflow_guard,
            true,
            session.send(
                Request {
                    method: Method::Post,
                    body: Some(json!({"item": {"@microsoft.graph.conflictBehavior": "fail"}})),
                    no_redirects: strict_create,
                    no_retry: strict_create,
                    ..Request::get(session_url)
                },
                &scope,
            ),
        )
        .await?
        .map_err(|error| {
            if strict_create && library_name_conflict(&error) {
                Error::LibraryNameConflict
            } else {
                error.into()
            }
        })?;
        let upload_url = created
            .body
            .get("uploadUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Upload("no upload URL in the answer".into()))?
            .to_owned();
        let upload_url = if strict_create {
            library_upload_url(&upload_url)
                .ok_or_else(|| Error::Upload("untrusted library upload session".into()))?
        } else {
            upload_url
        };
        let mut guard = SessionGuard {
            session: session.clone(),
            url: upload_url.clone(),
            armed: true,
            strict: strict_create,
        };
        let total = bytes.len() as u64;
        progress(0);
        let mut offset = 0;
        let mut failures = 0;
        while offset < total {
            let (start, end) = chunk_range_at(offset, total);
            let mut request = Request::anonymous_bytes(
                Method::Put,
                upload_url.clone(),
                vec![("Content-Range".to_owned(), content_range(start, end, total))],
                STANDARD.encode(&bytes[start as usize..=end as usize]),
            );
            request.no_redirects = strict_create;
            request.no_retry = strict_create;
            // Cancellation while the PUT is in flight leaves its outcome unknown.
            // Do not issue a cleanup request in that case.
            if strict_create {
                guard.disarm();
            }
            match library_upload_wait(session, workflow_guard, true, session.send(request, &scope))
                .await?
            {
                Ok(answer) if matches!(answer.status, 200 | 201) => {
                    // A completion or possible completion is never cleaned up as an item delete.
                    guard.disarm();
                    let mut uploaded = if strict_create {
                        if end + 1 != total {
                            return Err(Error::LibraryUploadUnconfirmed);
                        }
                        confirmed_library_upload(
                            answer.status,
                            answer.body,
                            destination,
                            file_name,
                            total,
                        )?
                    } else {
                        finished_item(answer.body)?
                    };
                    progress(100);
                    if let Some(shown_name) = shown_name {
                        uploaded.name = shown_name.to_owned();
                    }
                    uploaded.home_drive = home_drive;
                    return Ok(uploaded);
                }
                Ok(answer) => {
                    if strict_create
                        && (answer.status != 202
                            || next_expected_start(&answer.body) != Some(end + 1))
                    {
                        guard.disarm();
                        return Err(Error::LibraryUploadUnconfirmed);
                    }
                    if strict_create {
                        guard.armed = true;
                    }
                    failures = 0;
                    offset = end + 1;
                    progress(percent_done(offset, total).min(99));
                    // Give a caller cancelling after an acknowledged fragment a
                    // checkpoint while the session is known incomplete and cleanup is safe.
                    // Once the next PUT is attempted the guard is disarmed again.
                    if strict_create && offset < total {
                        tokio::task::yield_now().await;
                    }
                }
                Err(error) => {
                    if strict_create && library_name_conflict(&error) {
                        guard.armed = true;
                        return Err(Error::LibraryNameConflict);
                    }
                    if strict_create {
                        // A signed URL or its error text must never reach UI diagnostics.
                        // Do not probe or replay an uncertain fragment; the session expires.
                        guard.disarm();
                        return Err(Error::LibraryUploadUnconfirmed);
                    }
                    failures += 1;
                    if failures > MAX_CHUNK_RETRIES {
                        return Err(error.into());
                    }
                    if let Some(next) = resume_offset(session, &upload_url, &scope).await {
                        offset = next.min(total);
                    }
                }
            }
        }
        if strict_create {
            guard.disarm();
            Err(Error::LibraryUploadUnconfirmed)
        } else {
            Err(Error::Upload(
                "the last chunk did not finish the upload".into(),
            ))
        }
    }

    pub async fn resolve_share(&self, open_url: &str) -> Result<SharedFile> {
        let url = urls::shared_drive_item(&share_id(open_url));
        self.drive_item_request(&url).await
    }

    /// What the file at `open_url` says, as HTML. Only for the formats Graph converts, such as
    /// Loop components.
    pub async fn shared_file_as_html(&self, open_url: &str) -> Result<String> {
        let url = urls::shared_drive_item_as_html(&share_id(open_url));
        match self.html_request(self.session(), &url).await {
            Err(error) if unauthorized(&error) && self.has_home_drive() => {
                self.html_request(self.drive_session(true)?, &url).await
            }
            other => other,
        }
    }

    async fn html_request(&self, session: &Session, url: &str) -> Result<String> {
        let answer = session
            .request(Method::Get, url, &Scope::graph(FILES_SCOPE), None)
            .await?;
        match answer.body {
            serde_json::Value::String(html) => Ok(html),
            _ => Err(Error::Download("the file did not come as HTML".into())),
        }
    }

    pub async fn resolve_drive_item(&self, drive_id: &str, item_id: &str) -> Result<SharedFile> {
        let url = urls::drive_item(drive_id, item_id);
        self.drive_item_request(&url).await
    }

    /// A guest-org session cannot see a file that lives in the home OneDrive.
    /// A 401 there is retried with the home session.
    async fn drive_item_request(&self, url: &str) -> Result<SharedFile> {
        match self.item_request(self.session(), url).await {
            Err(error) if unauthorized(&error) && self.has_home_drive() => {
                self.item_request(self.drive_session(true)?, url).await
            }
            other => other,
        }
    }

    async fn item_request(&self, session: &Session, url: &str) -> Result<SharedFile> {
        let answer = session
            .request(Method::Get, url, &Scope::graph(FILES_SCOPE), None)
            .await?;
        shared_file(answer.body)
    }

    pub async fn download_range(
        &self,
        download_url: &str,
        start: u64,
        end: Option<u64>,
    ) -> Result<Vec<u8>> {
        let request = Request::anonymous_binary_get(
            download_url,
            vec![("Range".to_owned(), range_header(start, end))],
        );
        let answer = self
            .session()
            .send(request, &Scope::graph(FILES_SCOPE))
            .await
            .map_err(without_download_link)?;
        if start > 0 && answer.status != 206 {
            return Err(Error::Download(format!(
                "range ignored (HTTP {})",
                answer.status
            )));
        }
        Ok(decode_binary(download_url, answer)?.bytes)
    }

    pub async fn delete_uploaded(&self, drive_id: &str, item_id: &str, etag: &str) -> Result<()> {
        self.session()
            .send(
                delete_request(drive_id, item_id, etag),
                &Scope::graph(FILES_SCOPE),
            )
            .await?;
        Ok(())
    }

    /// `Some` is the sharing-link URL when Graph returned one. The chat message should
    /// carry that link: a specific-people grant is redeemed through it, not the item URL.
    pub async fn share_item(
        &self,
        file: &UploadedFile,
        recipients: &[Recipient],
    ) -> Result<Option<String>> {
        if recipients.is_empty() {
            return Ok(None);
        }
        let (url, body) = share_request(file, recipients);
        let answer = self
            .drive_session(file.home_drive)?
            .request(Method::Post, &url, &Scope::graph(FILES_SCOPE), Some(body))
            .await
            .map_err(share_error)?;
        Ok(answer
            .body
            .pointer("/link/webUrl")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }
}

fn unauthorized(error: &Error) -> bool {
    matches!(
        error,
        Error::Session(session::Error::Api { status: 401, .. })
    )
}

/// Sharing errors carry a generic message; the code and inner error in the body name the cause.
fn share_error(error: session::Error) -> Error {
    match error {
        session::Error::Api { status, body, .. } => {
            let code = body
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("");
            let detail = format!("HTTP {status}: {}", body.pointer("/error").unwrap_or(&body));
            // Only the organization's sharing policy. A 401 or a network error stays a failure
            // the user can retry, instead of the "does not allow sharing" notice.
            if code.eq_ignore_ascii_case("sharingFailed") {
                Error::SharingDenied(detail)
            } else {
                Error::Upload(format!("sharing answered {detail}"))
            }
        }
        other => other.into(),
    }
}

fn delete_request(drive_id: &str, item_id: &str, etag: &str) -> Request {
    let mut request = Request::delete(urls::drive_item(drive_id, item_id));
    if !etag.is_empty() {
        request.headers.push(("If-Match".into(), etag.into()));
    }
    request
}

/// A file in the home drive gets a specific-people link like Teams creates for a guest's chat
/// files: an invite fails there because the other org's people are not guests of the home tenant
/// yet, while a link lets them in when they open it.
fn share_request(file: &UploadedFile, recipients: &[Recipient]) -> (String, Value) {
    let recipients: Vec<Value> = recipients
        .iter()
        .map(|recipient| match recipient {
            Recipient::ObjectId(id) => json!({"objectId": id}),
            Recipient::Email(email) => json!({"email": email}),
        })
        .collect();
    if file.home_drive {
        return (
            urls::drive_item_create_link(&file.drive_id, &file.item_id),
            json!({"type": "view", "scope": "users", "recipients": recipients}),
        );
    }
    (
        urls::drive_item_invite(&file.drive_id, &file.item_id),
        json!({
            "recipients": recipients,
            "roles": ["read"],
            "requireSignIn": true,
            "sendInvitation": false,
        }),
    )
}

pub(crate) fn finished_item(body: Value) -> Result<UploadedFile> {
    let item: DriveItem = serde_json::from_value(body)?;
    let drive_id = item
        .drive_id()
        .ok_or_else(|| Error::Upload("the uploaded file has no drive".into()))?;
    Ok(UploadedFile {
        drive_id,
        item_id: item.id,
        name: item.name,
        web_url: item.web_url,
        web_dav_url: item.web_dav_url,
        etag: item.e_tag,
        home_drive: false,
    })
}

async fn resume_offset(session: &Session, upload_url: &str, scope: &Scope) -> Option<u64> {
    let request = Request {
        anonymous: true,
        ..Request::get(upload_url)
    };
    let answer = session.send(request, scope).await.ok()?;
    next_expected_start(&answer.body)
}

#[cfg(test)]
mod tests {
    struct NoExplicitUploadNetwork;
    impl session::Transport for NoExplicitUploadNetwork {
        fn check(&self) -> session::BoxFuture<'_, session::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn open(
            &self,
            _: session::App,
            _: bool,
        ) -> session::BoxFuture<'_, session::Result<Option<session::OpenedTab>>> {
            panic!("no actual network")
        }
        fn wake(&self, _: session::App) -> session::BoxFuture<'_, session::Result<()>> {
            panic!("no actual network")
        }
        fn diagnose(
            &self,
            _: &'static [session::App],
        ) -> session::BoxFuture<'_, session::Result<session::Diagnosis>> {
            panic!("no actual network")
        }
    }

    #[tokio::test]
    async fn explicit_library_upload_guard_stops_delayed_probe_and_refuses_stale_write() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        let session =
            session::Session::with_transport(Arc::new(NoExplicitUploadNetwork), Default::default())
                .await
                .unwrap();
        let key = session.cache_key();
        let cancelled = Arc::new(AtomicBool::new(false));
        let other = cancelled.clone();
        let reached = AtomicBool::new(false);
        let change = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            other.store(true, Ordering::Release);
        });
        let result = super::library_upload_wait(&session, Some((&cancelled, key)), false, async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            reached.store(true, Ordering::Release);
        })
        .await;
        change.await.unwrap();
        assert!(matches!(
            result,
            Err(crate::error::Error::LibraryItemChanged)
        ));
        assert!(!reached.load(Ordering::Acquire));
        cancelled.store(false, Ordering::Release);
        session.end_token_cooldowns();
        let write = super::library_upload_wait(&session, Some((&cancelled, key)), true, async {
            reached.store(true, Ordering::Release);
        })
        .await;
        assert!(matches!(
            write,
            Err(crate::error::Error::LibraryUploadUnconfirmed)
        ));
        assert!(!reached.load(Ordering::Acquire));
    }

    #[test]
    fn numbered_name_goes_before_the_extension() {
        assert_eq!(super::numbered_name("plan.pdf", 0), "plan.pdf");
        assert_eq!(super::numbered_name("plan.pdf", 1), "plan 1.pdf");
        assert_eq!(
            super::numbered_name("archive.tar.gz", 2),
            "archive.tar 2.gz"
        );
        assert_eq!(super::numbered_name("README", 3), "README 3");
        assert_eq!(super::numbered_name(".env", 1), ".env 1");
    }

    use super::*;

    #[test]
    fn discarding_an_upload_only_deletes_the_uploaded_version() {
        let etag = r#""{GUID},2""#;
        let request = delete_request("drive", "item", etag);
        assert_eq!(request.method, Method::Delete);
        assert_eq!(request.url, urls::drive_item("drive", "item"));
        assert_eq!(request.headers, [("If-Match".to_owned(), etag.to_owned())]);
    }

    #[test]
    fn etag_guid_is_the_part_between_braces() {
        assert_eq!(
            etag_guid("\"{4F2A9C1E-0B7D-4C3A-9E55-1A2B3C4D5E6F},3\""),
            Some("4F2A9C1E-0B7D-4C3A-9E55-1A2B3C4D5E6F".to_owned())
        );
        assert_eq!(etag_guid("\"abc,3\""), None);
        assert_eq!(etag_guid("{}"), None);
        assert_eq!(etag_guid(""), None);
    }

    #[test]
    fn share_id_is_base64url_without_padding() {
        assert_eq!(share_id("a"), "u!YQ");
        assert_eq!(share_id("ab"), "u!YWI");
        assert_eq!(share_id("abc"), "u!YWJj");
        assert_eq!(share_id("a?>"), "u!YT8-");
        let id = share_id("https://contoso.sharepoint.com/:w:/r/sites/x/Doc.docx?d=w1&csf=1");
        assert!(id.starts_with("u!") && !id.contains(['=', '+', '/']));
    }

    #[test]
    fn a_failed_download_does_not_show_the_link() {
        let error = session::Error::api(
            403,
            "https://contoso.sharepoint.com/_layouts/15/download.aspx?tempauth=secret",
            json!("expired"),
        );
        assert_eq!(
            without_download_link(error).to_string(),
            "HTTP 403: \"expired\" (https://contoso.sharepoint.com)"
        );
    }

    #[test]
    fn download_ranges_cover_the_file_in_order() {
        assert!(download_ranges(0, 10).is_empty());
        assert_eq!(download_ranges(1, 10), vec![(0, 0)]);
        assert_eq!(download_ranges(10, 10), vec![(0, 9)]);
        assert_eq!(download_ranges(25, 10), vec![(0, 9), (10, 19), (20, 24)]);
        let ranges = download_ranges(2 * DOWNLOAD_CHUNK_BYTES + 5, DOWNLOAD_CHUNK_BYTES);
        assert_eq!(ranges.len(), 3);
        assert_eq!(
            ranges[2],
            (2 * DOWNLOAD_CHUNK_BYTES, 2 * DOWNLOAD_CHUNK_BYTES + 4)
        );
    }

    #[test]
    fn range_header_is_inclusive() {
        assert_eq!(range_header(0, Some(4_194_303)), "bytes=0-4194303");
        assert_eq!(range_header(8_388_608, None), "bytes=8388608-");
    }

    #[test]
    fn share_and_item_lookups_keep_the_download_url_by_not_selecting_fields() {
        assert!(!urls::shared_drive_item("u!abc").contains("$select"));
        assert!(!urls::drive_item("b!d", "01ABC").contains("$select"));
    }

    #[test]
    fn a_file_without_a_download_link_is_an_error() {
        assert!(shared_file(json!({"name": "a", "size": 1})).is_err());
        let shared = shared_file(json!({
            "name": "a", "size": 1, "@microsoft.graph.downloadUrl": "https://dl.example/a"
        }))
        .unwrap();
        assert_eq!(shared.download_url, "https://dl.example/a");
    }

    #[test]
    fn shared_item_reads_the_download_url() {
        let item: SharedItem = serde_json::from_value(json!({
            "id": "1", "name": "plan.pdf", "size": 12,
            "@microsoft.graph.downloadUrl": "https://dl.example/x"
        }))
        .unwrap();
        assert_eq!(item.download_url.as_deref(), Some("https://dl.example/x"));
        assert_eq!(item.size, Some(12));
        let without_size: SharedItem =
            serde_json::from_value(json!({"id": "1", "name": "a"})).unwrap();
        assert_eq!(without_size.size, None);
    }

    #[test]
    fn small_files_are_one_chunk() {
        assert_eq!(chunk_ranges(1), vec![(0, 0)]);
        assert_eq!(
            chunk_ranges(UPLOAD_CHUNK_BYTES),
            vec![(0, UPLOAD_CHUNK_BYTES - 1)]
        );
        assert!(chunk_ranges(0).is_empty());
    }

    #[test]
    fn chunks_are_multiples_of_320_kib_except_the_last() {
        let total = 2 * UPLOAD_CHUNK_BYTES + 12_345;
        let ranges = chunk_ranges(total);
        assert_eq!(ranges.len(), 3);
        for (start, end) in &ranges[..2] {
            assert_eq!((end + 1 - start) % CHUNK_UNIT_BYTES, 0);
            assert_eq!(end + 1 - start, UPLOAD_CHUNK_BYTES);
        }
        let (last_start, last_end) = ranges[2];
        assert_eq!(last_end + 1 - last_start, 12_345);
        assert_eq!(last_end + 1, total);
    }

    #[test]
    fn chunks_are_contiguous_and_cover_the_file() {
        let total = 3 * UPLOAD_CHUNK_BYTES - 7;
        let ranges = chunk_ranges(total);
        assert_eq!(ranges[0].0, 0);
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].1 + 1, pair[1].0);
        }
        assert_eq!(ranges.last().unwrap().1 + 1, total);
    }

    #[test]
    fn resume_offset_comes_from_the_next_expected_range() {
        assert_eq!(
            next_expected_start(&json!({"nextExpectedRanges": ["1310720-"]})),
            Some(1_310_720)
        );
        assert_eq!(
            next_expected_start(&json!({"nextExpectedRanges": ["26-100", "200-"]})),
            Some(26)
        );
        assert_eq!(
            next_expected_start(&json!({"nextExpectedRanges": []})),
            None
        );
        assert_eq!(next_expected_start(&json!({})), None);
    }

    #[test]
    fn chunk_size_stays_well_under_the_evaluate_timeout() {
        assert_eq!(UPLOAD_CHUNK_BYTES, 1_310_720);
        assert_eq!(chunk_range_at(1_310_720, 2_000_000), (1_310_720, 1_999_999));
    }

    #[test]
    fn content_range_header_matches_graph() {
        assert_eq!(
            content_range(0, 5_242_879, 6_000_000),
            "bytes 0-5242879/6000000"
        );
    }

    #[test]
    fn progress_is_a_percentage() {
        assert_eq!(percent_done(0, 200), 0);
        assert_eq!(percent_done(50, 200), 25);
        assert_eq!(percent_done(200, 200), 100);
        assert_eq!(percent_done(5, 0), 100);
    }

    #[test]
    fn only_sharing_failed_is_a_denied_share() {
        let denied = share_error(session::Error::api(
            403,
            "https://graph.microsoft.com/createLink",
            json!({"error": {"code": "sharingFailed", "message": "blocked"}}),
        ));
        assert!(matches!(denied, Error::SharingDenied(_)));
        let unauthorized = share_error(session::Error::api(
            401,
            "https://graph.microsoft.com/createLink",
            json!({"error": {"code": "InvalidAuthenticationToken", "message": "no"}}),
        ));
        assert!(matches!(unauthorized, Error::Upload(_)));
    }

    #[test]
    fn a_home_drive_file_is_shared_with_a_specific_people_link() {
        let file = UploadedFile {
            drive_id: "d".into(),
            item_id: "i".into(),
            name: "a.xlsx".into(),
            web_url: "https://x/web".into(),
            web_dav_url: None,
            etag: "\"{AAAA},1\"".into(),
            home_drive: true,
        };
        let (url, body) = share_request(&file, &[Recipient::Email("ada@example.com".into())]);
        assert!(url.ends_with("/drives/d/items/i/createLink"));
        assert_eq!(
            body,
            json!({"type": "view", "scope": "users", "recipients": [{"email": "ada@example.com"}]})
        );
        let (url, _) = share_request(
            &UploadedFile {
                home_drive: false,
                ..file
            },
            &[Recipient::ObjectId("u".into())],
        );
        assert!(url.ends_with("/drives/d/items/i/invite"));
    }

    #[test]
    fn uploaded_file_reference_prefers_the_webdav_url() {
        let mut file = UploadedFile {
            drive_id: "d".into(),
            item_id: "i".into(),
            name: "a.pdf".into(),
            web_url: "https://x/web".into(),
            web_dav_url: Some("https://x/dav".into()),
            etag: "\"{AAAA},1\"".into(),
            home_drive: false,
        };
        let reference = file.reference().unwrap();
        assert_eq!(reference.attachment_id, "AAAA");
        assert_eq!(reference.content_url, "https://x/dav");
        file.web_dav_url = None;
        assert_eq!(file.reference().unwrap().content_url, "https://x/web");
        file.etag = "nope".into();
        assert!(file.reference().is_none());
    }

    #[test]
    fn drive_item_answer_parses() {
        let item = finished_item(json!({
            "id": "01F", "name": "a.pdf", "webUrl": "https://x/web",
            "webDavUrl": "https://x/dav", "eTag": "\"{AAAA},2\"",
            "parentReference": {"driveId": "b!d"}
        }))
        .unwrap();
        assert_eq!(item.drive_id, "b!d");
        assert_eq!(item.item_id, "01F");
        assert_eq!(item.web_dav_url.as_deref(), Some("https://x/dav"));
    }
}
