use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;
use session::trusted_url::{sharepoint_copy_monitor_url, sharepoint_copy_origin};
use session::{
    CopyItemExpectation, CopyItemKind, CopyMonitorReport, CopyReadError, CopySubmission,
};
use tokio::time::{Instant, sleep, timeout_at};

use super::DriveEntry;
use crate::client::Graph;
use crate::error::{Error, Result};
use crate::files::DriveFolder;

/// Read-only preparation for a copy to an immediate child folder in the same
/// library. A fresh source eTag is not a server-side snapshot of the copied
/// version; the copy uses the latest version at the service's execution time.
pub struct LibraryCopyPreparation {
    source_id: String,
    parent: DriveFolder,
    destination: DriveFolder,
    name: String,
    size: u64,
    origin: String,
}

/// A completed monitor response identifies an item to verify, not confirmed
/// success. Do not follow resourceLocation or a redirect from the monitor.
#[derive(Debug, PartialEq, Eq)]
pub enum LibraryCopyProgress {
    Pending,
    VerifyItem(String),
    Conflict,
    Failed,
    Unconfirmed,
}

/// Result of a single copy attempt. None of the unsuccessful outcomes is a
/// promise that the server left the destination untouched after submission.
#[derive(Debug, PartialEq, Eq)]
pub enum LibraryCopyOutcome {
    NotSubmitted,
    Unconfirmed,
    ServiceConflict,
    ServiceFailed,
    Verified(String),
}

const COPY_DEADLINE: Duration = Duration::from_secs(60);
const COPY_POLL_LIMIT: usize = 20;
const COPY_MIN_POLL_DELAY: Duration = Duration::from_secs(1);
const COPY_DEFAULT_POLL_DELAY: Duration = Duration::from_secs(2);
const COPY_MAX_RETRY_AFTER: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
struct PollLimits {
    count: usize,
    minimum: Duration,
    default: Duration,
    max_retry_after: Duration,
}

const POLL_LIMITS: PollLimits = PollLimits {
    count: COPY_POLL_LIMIT,
    minimum: COPY_MIN_POLL_DELAY,
    default: COPY_DEFAULT_POLL_DELAY,
    max_retry_after: COPY_MAX_RETRY_AFTER,
};

/// Poll only the handle obtained from this operation's real response header.
/// A terminal report still needs a distinct, exact, fresh Graph item read.
/// No recovery by destination name, no cleanup and no repeating the POST.
async fn observe_copy<P, PF, V, VF>(
    preparation: &LibraryCopyPreparation,
    deadline: Instant,
    limits: PollLimits,
    current: impl Fn() -> bool,
    initial_retry_after: Option<Duration>,
    mut poll: P,
    mut verify: V,
) -> LibraryCopyOutcome
where
    P: FnMut() -> PF,
    PF: Future<Output = Option<CopyMonitorReport>>,
    V: FnMut(String) -> VF,
    VF: Future<Output = bool>,
{
    let mut next_delay = initial_retry_after;
    for attempt in 0..limits.count {
        if !current() || Instant::now() >= deadline {
            return LibraryCopyOutcome::Unconfirmed;
        }
        let delay = next_delay.unwrap_or(limits.default).max(limits.minimum);
        if delay > limits.max_retry_after
            || deadline.saturating_duration_since(Instant::now()) <= delay
        {
            break;
        }
        sleep(delay).await;
        if !current() || Instant::now() >= deadline {
            break;
        }
        let Ok(Some(report)) = timeout_at(deadline, poll()).await else {
            return LibraryCopyOutcome::Unconfirmed;
        };
        if !current() || Instant::now() >= deadline {
            return LibraryCopyOutcome::Unconfirmed;
        }
        match preparation.classify_monitor(report.status, &report.body) {
            LibraryCopyProgress::Pending => {
                if attempt + 1 == limits.count {
                    break;
                }
                // Do not accelerate a server-requested long backoff.
                // The next loop checks it against both limits and deadline.
                next_delay = report.retry_after;
            }
            LibraryCopyProgress::VerifyItem(id) => {
                let verified = matches!(timeout_at(deadline, verify(id.clone())).await, Ok(true));
                return if verified && current() && Instant::now() < deadline {
                    LibraryCopyOutcome::Verified(id)
                } else {
                    LibraryCopyOutcome::Unconfirmed
                };
            }
            LibraryCopyProgress::Conflict => return LibraryCopyOutcome::ServiceConflict,
            LibraryCopyProgress::Failed => return LibraryCopyOutcome::ServiceFailed,
            LibraryCopyProgress::Unconfirmed => break,
        }
    }
    LibraryCopyOutcome::Unconfirmed
}

fn path_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'!' | b'-' | b'_'))
}

fn absent(raw: &Value, facet: &str) -> bool {
    raw.get(facet).is_none_or(Value::is_null)
}

fn candidate_children(parent: &DriveFolder, source: &DriveEntry, destination: &DriveEntry) -> bool {
    path_id(&parent.drive_id)
        && path_id(&parent.item_id)
        && path_id(&source.id)
        && path_id(&destination.id)
        && !source.is_folder()
        && destination.is_folder()
        && source.can_modify_in(parent)
        && destination.can_modify_in(parent)
        && source.id != destination.id
        && !source.name.trim().is_empty()
        && !destination.name.trim().is_empty()
}

impl LibraryCopyPreparation {
    // The origins are returned only by strict native item verification.
    // Their equality never authorizes forwarding a credential to SharePoint.
    fn from_origins(
        parent: &DriveFolder,
        source: &DriveEntry,
        destination: &DriveEntry,
        source_origin: String,
        destination_origin: String,
    ) -> Result<Self> {
        if !candidate_children(parent, source, destination)
            || source_origin != destination_origin
            || sharepoint_copy_origin(&source_origin).as_deref() != Some(source_origin.as_str())
        {
            return Err(Error::LibraryItemChanged);
        }
        Ok(Self {
            source_id: source.id.clone(),
            parent: parent.clone(),
            destination: destination.folder(),
            name: source.name.clone(),
            size: source.size,
            origin: source_origin,
        })
    }

    /// The caller must pass the actual 202 response Location header, not a
    /// location property in the body. The URL is only for anonymous, no-redirect
    /// monitoring and never for logging, clipboard, persistence or a browser.
    pub fn accepts_monitor_location(&self, status: u16, location_header: &str) -> bool {
        status == 202 && sharepoint_copy_monitor_url(&self.origin, location_header).is_some()
    }

    /// Read only known status shapes. 100% is not sufficient. A 303 with no
    /// verified ID remains unconfirmed and its Location must not be followed.
    pub fn classify_monitor(&self, status: u16, body: &Value) -> LibraryCopyProgress {
        if !matches!(status, 200 | 202) {
            return LibraryCopyProgress::Unconfirmed;
        }
        match body.get("status").and_then(Value::as_str) {
            Some("notStarted" | "inProgress" | "waiting") if absent(body, "error") => {
                LibraryCopyProgress::Pending
            }
            Some("completed") if absent(body, "error") => body
                .get("resourceId")
                .and_then(Value::as_str)
                .filter(|id| self.new_item_id(id))
                .map_or(LibraryCopyProgress::Unconfirmed, |id| {
                    LibraryCopyProgress::VerifyItem(id.to_owned())
                }),
            Some("failed") => {
                if body.pointer("/error/code").and_then(Value::as_str) == Some("nameAlreadyExists")
                {
                    LibraryCopyProgress::Conflict
                } else {
                    LibraryCopyProgress::Failed
                }
            }
            _ => LibraryCopyProgress::Unconfirmed,
        }
    }

    fn new_item_id(&self, id: &str) -> bool {
        path_id(id)
            && id != self.source_id
            && id != self.parent.item_id
            && id != self.destination.item_id
    }

    fn result_expectation<'a>(&'a self, id: &'a str) -> Option<CopyItemExpectation<'a>> {
        self.new_item_id(id).then_some(CopyItemExpectation {
            drive: &self.destination.drive_id,
            parent: &self.destination.item_id,
            item: id,
            name: &self.name,
            kind: CopyItemKind::ResultFile { size: self.size },
        })
    }
}

/// Both exact observations must belong to this operation's original session;
/// a cancelled or replaced session stops before the next read. This pure
/// orchestration is also used by the tests, with synthetic reader answers.
async fn prepare_from_reads<'a, R, F>(
    parent: &'a DriveFolder,
    source: &'a DriveEntry,
    destination: &'a DriveEntry,
    current: impl Fn() -> bool,
    mut read: R,
) -> Result<Option<LibraryCopyPreparation>>
where
    R: FnMut(CopyItemExpectation<'a>) -> F,
    F: Future<Output = std::result::Result<String, CopyReadError>>,
{
    if !candidate_children(parent, source, destination) {
        return Err(Error::LibraryItemChanged);
    }
    let source_tag = source.e_tag.as_deref().ok_or(Error::LibraryItemChanged)?;
    let dest_tag = destination
        .e_tag
        .as_deref()
        .ok_or(Error::LibraryItemChanged)?;
    if !current() {
        return Ok(None);
    }
    let source_result = read(CopyItemExpectation {
        drive: &parent.drive_id,
        parent: &parent.item_id,
        item: &source.id,
        name: &source.name,
        kind: CopyItemKind::ListedFile {
            size: source.size,
            e_tag: source_tag,
        },
    })
    .await;
    if !current() {
        return Ok(None);
    }
    let source_origin = match source_result {
        Ok(origin) => origin,
        Err(CopyReadError::Changed) => return Err(Error::LibraryItemChanged),
        Err(_) => return Ok(None),
    };
    let dest_result = read(CopyItemExpectation {
        drive: &parent.drive_id,
        parent: &parent.item_id,
        item: &destination.id,
        name: &destination.name,
        kind: CopyItemKind::ListedFolder { e_tag: dest_tag },
    })
    .await;
    if !current() {
        return Ok(None);
    }
    let destination_origin = match dest_result {
        Ok(origin) => origin,
        Err(CopyReadError::Changed) => return Err(Error::LibraryItemChanged),
        Err(_) => return Ok(None),
    };
    LibraryCopyPreparation::from_origins(
        parent,
        source,
        destination,
        source_origin,
        destination_origin,
    )
    .map(Some)
}

impl Graph {
    /// Read-only, native, fixed Graph GET of both selected direct children.
    /// No browser path, redirects or raw metadata returned by Session.
    async fn prepare_library_copy(
        &self,
        parent: &DriveFolder,
        source: &DriveEntry,
        destination: &DriveEntry,
        expected_key: (u64, u64),
        cancelled: &AtomicBool,
    ) -> Result<Option<LibraryCopyPreparation>> {
        let session = self.session();
        let current = || {
            session.is_native()
                && !session.is_revoked()
                && !cancelled.load(Ordering::Acquire)
                && session.cache_key() == expected_key
        };
        prepare_from_reads(parent, source, destination, current, |target| async move {
            session
                .read_library_copy_origin(expected_key, &target, cancelled)
                .await
        })
        .await
    }

    /// One conservative library-file copy attempt. No UI/Remote caller is
    /// enabled yet. The future caller must obtain explicit confirmation and
    /// exclude conflicting mutations in the active library; the destination
    /// inherits its own permissions and only the latest source version is copied.
    /// Stopping observation after dispatch is not a remote cancellation.
    pub async fn copy_library_file_once(
        &self,
        parent: &DriveFolder,
        source: &DriveEntry,
        destination: &DriveEntry,
        expected_key: (u64, u64),
        cancelled: &AtomicBool,
    ) -> Result<LibraryCopyOutcome> {
        let session = self.session();
        let key = expected_key;
        let current = || {
            !cancelled.load(Ordering::Acquire)
                && !session.is_revoked()
                && session.cache_key() == key
        };
        if !current() || !session.is_native() {
            return Ok(LibraryCopyOutcome::NotSubmitted);
        }
        // One absolute deadline includes preflight, token/queue wait,
        // submission, polling and independent result verification.
        let deadline = Instant::now() + COPY_DEADLINE;
        let Ok(preflight) = timeout_at(
            deadline,
            self.prepare_library_copy(parent, source, destination, key, cancelled),
        )
        .await
        else {
            return Ok(LibraryCopyOutcome::NotSubmitted);
        };
        let Some(preparation) = preflight? else {
            return Ok(LibraryCopyOutcome::NotSubmitted);
        };
        if !current() || Instant::now() >= deadline {
            return Ok(LibraryCopyOutcome::NotSubmitted);
        }
        let source_target = CopyItemExpectation {
            drive: &parent.drive_id,
            parent: &parent.item_id,
            item: &source.id,
            name: &source.name,
            kind: CopyItemKind::ListedFile {
                size: source.size,
                e_tag: source.e_tag.as_deref().ok_or(Error::LibraryItemChanged)?,
            },
        };
        let destination_target = CopyItemExpectation {
            drive: &parent.drive_id,
            parent: &parent.item_id,
            item: &destination.id,
            name: &destination.name,
            kind: CopyItemKind::ListedFolder {
                e_tag: destination
                    .e_tag
                    .as_deref()
                    .ok_or(Error::LibraryItemChanged)?,
            },
        };
        let submitted = timeout_at(
            deadline,
            session.submit_library_copy_once(
                key,
                &source_target,
                &destination_target,
                &preparation.origin,
                cancelled,
            ),
        )
        .await;
        let monitor = match submitted {
            Ok(CopySubmission::NotSubmitted) => return Ok(LibraryCopyOutcome::NotSubmitted),
            Ok(CopySubmission::Accepted(monitor)) => monitor,
            // A timed-out submit could have dispatched. Never label it as
            // safe to repeat and never cancel/delete anything remotely.
            _ => return Ok(LibraryCopyOutcome::Unconfirmed),
        };
        let monitor = &monitor;
        let preparation = &preparation;
        Ok(observe_copy(
            preparation,
            deadline,
            POLL_LIMITS,
            current,
            monitor.initial_retry_after(),
            || monitor.poll(session, cancelled),
            |id| async move {
                self.verify_library_copy_result(preparation, &id, key, cancelled)
                    .await
            },
        )
        .await)
    }

    /// Independently verify the resource ID from a completed report obtained
    /// at the validated original monitor URL with a fresh Graph GET.
    /// Never fetch the monitor's resourceLocation.
    /// The size check is a conservative consistency check, not content proof.
    async fn verify_library_copy_result(
        &self,
        preparation: &LibraryCopyPreparation,
        resource_id: &str,
        expected_key: (u64, u64),
        cancelled: &AtomicBool,
    ) -> bool {
        let Some(target) = preparation.result_expectation(resource_id) else {
            return false;
        };
        self.session()
            .read_library_copy_origin(expected_key, &target, cancelled)
            .await
            .is_ok_and(|origin| origin == preparation.origin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> (DriveFolder, DriveEntry, DriveEntry, Value, Value) {
        let parent = DriveFolder {
            drive_id: "b!drive".into(),
            item_id: "parent".into(),
        };
        let source = json!({
            "id": "source", "name": "Report.docx", "size": 42, "file": {}, "eTag": "\"v1\"",
            "webUrl": "https://contoso.sharepoint.com/sites/Team/Library/Report.docx",
            "parentReference": { "driveId": "b!drive", "id": "parent" }
        });
        let destination = json!({
            "id": "folder", "name": "Archive", "folder": {}, "eTag": "\"folder1\"",
            "webUrl": "https://contoso.sharepoint.com/sites/Team/Library/Archive",
            "parentReference": { "driveId": "b!drive", "id": "parent" }
        });
        (
            parent,
            serde_json::from_value(source.clone()).unwrap(),
            serde_json::from_value(destination.clone()).unwrap(),
            source,
            destination,
        )
    }

    const ORIGIN: &str = "https://contoso.sharepoint.com";

    #[test]
    fn library_copy_requires_fresh_ordinary_direct_children() {
        let (parent, source, destination, _, _) = fixture();
        assert!(
            LibraryCopyPreparation::from_origins(
                &parent,
                &source,
                &destination,
                ORIGIN.into(),
                ORIGIN.into()
            )
            .is_ok()
        );
        assert!(
            LibraryCopyPreparation::from_origins(
                &parent,
                &source,
                &destination,
                ORIGIN.into(),
                "https://other.sharepoint.com".into()
            )
            .is_err()
        );
        assert!(
            LibraryCopyPreparation::from_origins(
                &parent,
                &source,
                &destination,
                "https://bad.invalid".into(),
                "https://bad.invalid".into()
            )
            .is_err()
        );
        for changed in [
            DriveEntry {
                child_count: Some(0),
                ..source.clone()
            },
            DriveEntry {
                parent_item_id: Some("other".into()),
                ..source.clone()
            },
            DriveEntry {
                drive_id: "foreign".into(),
                ..source.clone()
            },
            DriveEntry {
                id: parent.item_id.clone(),
                ..source.clone()
            },
            DriveEntry {
                e_tag: None,
                ..source.clone()
            },
        ] {
            assert!(
                LibraryCopyPreparation::from_origins(
                    &parent,
                    &changed,
                    &destination,
                    ORIGIN.into(),
                    ORIGIN.into()
                )
                .is_err()
            );
        }
        let wrong_destination = DriveEntry {
            child_count: None,
            ..destination.clone()
        };
        assert!(
            LibraryCopyPreparation::from_origins(
                &parent,
                &source,
                &wrong_destination,
                ORIGIN.into(),
                ORIGIN.into()
            )
            .is_err()
        );
    }

    #[test]
    fn library_copy_monitor_never_treats_acceptance_or_progress_as_success() {
        let prep = prepared();
        let monitor = "https://contoso.sharepoint.com/sites/Team/_api/v2.1/monitor/4A3407B5-88FC-4504-8B21-0AABD3412717";
        assert!(prep.accepts_monitor_location(202, monitor));
        assert!(!prep.accepts_monitor_location(200, monitor));
        assert_eq!(
            prep.classify_monitor(
                202,
                &json!({"status":"inProgress", "percentageComplete":100})
            ),
            LibraryCopyProgress::Pending
        );
        for status in [200, 202] {
            assert_eq!(prep.classify_monitor(status, &json!({"status":"completed","resourceId":"new-id","resourceLocation":"https://bad.invalid"})), LibraryCopyProgress::VerifyItem("new-id".into()));
        }
        for id in ["", "source", "folder", "parent", "../escape", "id/path"] {
            assert_eq!(
                prep.classify_monitor(200, &json!({"status":"completed","resourceId":id})),
                LibraryCopyProgress::Unconfirmed
            );
        }
        assert_eq!(
            prep.classify_monitor(303, &json!({"status":"completed","resourceId":"new-id"})),
            LibraryCopyProgress::Unconfirmed
        );
        assert_eq!(
            prep.classify_monitor(202, &json!({"percentageComplete":100})),
            LibraryCopyProgress::Unconfirmed
        );
        assert_eq!(
            prep.classify_monitor(
                200,
                &json!({"status":"failed","error":{"code":"nameAlreadyExists"}})
            ),
            LibraryCopyProgress::Conflict
        );
        assert_eq!(
            prep.classify_monitor(
                200,
                &json!({"status":"failed","error":{"message":"secret"}})
            ),
            LibraryCopyProgress::Failed
        );
    }

    #[test]
    fn library_copy_result_requires_exact_distinct_new_file_at_destination() {
        let prep = prepared();
        let target = prep.result_expectation("new-id").unwrap();
        assert_eq!(target.drive, "b!drive");
        assert_eq!(target.parent, "folder");
        assert_eq!(target.item, "new-id");
        assert_eq!(target.name, "Report.docx");
        assert!(target.kind == CopyItemKind::ResultFile { size: 42 });
        for id in ["", "source", "folder", "parent", "../escape"] {
            assert!(prep.result_expectation(id).is_none());
        }
    }

    fn prepared() -> LibraryCopyPreparation {
        let (parent, source, dest, _, _) = fixture();
        LibraryCopyPreparation::from_origins(&parent, &source, &dest, ORIGIN.into(), ORIGIN.into())
            .unwrap()
    }

    fn instant_limits(count: usize) -> PollLimits {
        PollLimits {
            count,
            minimum: Duration::ZERO,
            default: Duration::ZERO,
            max_retry_after: Duration::from_secs(10),
        }
    }

    fn report(status: u16, body: Value) -> Option<CopyMonitorReport> {
        Some(CopyMonitorReport {
            status,
            body,
            retry_after: None,
        })
    }

    #[tokio::test]
    async fn library_copy_observation_requires_independent_verified_item() {
        use std::{cell::RefCell, collections::VecDeque, future::ready};
        let prep = prepared();
        let responses = RefCell::new(VecDeque::from([
            report(
                202,
                json!({"status":"inProgress", "percentageComplete":100}),
            ),
            report(
                202,
                json!({"status":"completed", "resourceId":"new-id",
                "resourceLocation":"https://bad.invalid/never"}),
            ),
        ]));
        let ids = RefCell::new(Vec::new());
        let outcome = observe_copy(
            &prep,
            Instant::now() + Duration::from_secs(1),
            instant_limits(3),
            || true,
            None,
            || ready(responses.borrow_mut().pop_front().unwrap()),
            |id| {
                ids.borrow_mut().push(id);
                ready(true)
            },
        )
        .await;
        assert_eq!(outcome, LibraryCopyOutcome::Verified("new-id".into()));
        assert_eq!(&*ids.borrow(), &["new-id"]);
        assert!(responses.borrow().is_empty());

        for verified in [false, true] {
            let current = AtomicBool::new(true);
            let result = observe_copy(
                &prep,
                Instant::now() + Duration::from_secs(1),
                instant_limits(1),
                || current.load(Ordering::Acquire),
                None,
                || {
                    ready(report(
                        200,
                        json!({"status":"completed", "resourceId":"new-id"}),
                    ))
                },
                |_| {
                    current.store(false, Ordering::Release);
                    ready(verified)
                },
            )
            .await;
            assert_eq!(result, LibraryCopyOutcome::Unconfirmed);
        }
    }

    #[tokio::test]
    async fn library_copy_observation_bounds_polls_deadline_and_retry_after() {
        use std::{
            cell::Cell,
            future::{pending, ready},
        };
        let prep = prepared();
        let count = Cell::new(0);
        let outcome = observe_copy(
            &prep,
            Instant::now() + Duration::from_secs(1),
            instant_limits(3),
            || true,
            None,
            || {
                count.set(count.get() + 1);
                ready(report(202, json!({"status":"inProgress"})))
            },
            |_| ready(false),
        )
        .await;
        assert_eq!(outcome, LibraryCopyOutcome::Unconfirmed);
        assert_eq!(count.get(), 3);
        count.set(0);
        let outcome = observe_copy(
            &prep,
            Instant::now() + Duration::from_secs(1),
            instant_limits(20),
            || true,
            None,
            || {
                count.set(count.get() + 1);
                ready(Some(CopyMonitorReport {
                    status: 202,
                    body: json!({"status":"inProgress"}),
                    retry_after: Some(Duration::from_secs(40)),
                }))
            },
            |_| ready(false),
        )
        .await;
        assert_eq!(outcome, LibraryCopyOutcome::Unconfirmed);
        assert_eq!(count.get(), 1);
        let outcome = observe_copy(
            &prep,
            Instant::now() + Duration::from_secs(1),
            instant_limits(20),
            || true,
            Some(Duration::MAX),
            || -> std::future::Ready<Option<CopyMonitorReport>> { panic!("no early first poll") },
            |_| ready(false),
        )
        .await;
        assert_eq!(outcome, LibraryCopyOutcome::Unconfirmed);
        let outcome = observe_copy(
            &prep,
            Instant::now() + Duration::from_millis(10),
            instant_limits(20),
            || true,
            None,
            || pending::<Option<CopyMonitorReport>>(),
            |_| ready(false),
        )
        .await;
        assert_eq!(outcome, LibraryCopyOutcome::Unconfirmed);
    }

    #[tokio::test]
    async fn library_copy_observation_does_not_verify_unknown_or_stopped_reports() {
        use std::future::ready;
        let prep = prepared();
        for (status, body, expected) in [
            (
                303,
                json!({"status":"completed","resourceId":"new-id"}),
                LibraryCopyOutcome::Unconfirmed,
            ),
            (
                202,
                json!({"status":"completed","resourceId":"source"}),
                LibraryCopyOutcome::Unconfirmed,
            ),
            (
                200,
                json!({"status":"failed","error":{"code":"nameAlreadyExists"}}),
                LibraryCopyOutcome::ServiceConflict,
            ),
            (
                200,
                json!({"status":"failed","error":{"message":"secret"}}),
                LibraryCopyOutcome::ServiceFailed,
            ),
        ] {
            let result = observe_copy(
                &prep,
                Instant::now() + Duration::from_secs(1),
                instant_limits(2),
                || true,
                None,
                || ready(report(status, body.clone())),
                |_| -> std::future::Ready<bool> { panic!("no independent item read") },
            )
            .await;
            assert_eq!(result, expected);
        }
        let current = AtomicBool::new(true);
        let result = observe_copy(
            &prep,
            Instant::now() + Duration::from_secs(1),
            instant_limits(2),
            || current.load(Ordering::Acquire),
            None,
            || {
                current.store(false, Ordering::Release);
                ready(report(
                    200,
                    json!({"status":"completed","resourceId":"new-id"}),
                ))
            },
            |_| -> std::future::Ready<bool> { panic!("stopped after monitor") },
        )
        .await;
        assert_eq!(result, LibraryCopyOutcome::Unconfirmed);
    }

    struct ReadTab(session::TabControl);
    impl session::Transport for ReadTab {
        fn check(&self) -> session::BoxFuture<'_, session::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn open(
            &self,
            app: session::App,
            with_events: bool,
        ) -> session::BoxFuture<'_, session::Result<Option<session::OpenedTab>>> {
            assert_eq!(app, session::App::Teams);
            assert!(!with_events);
            Box::pin(async { Ok(Some((self.0.clone(), None))) })
        }
        fn wake(&self, _app: session::App) -> session::BoxFuture<'_, session::Result<()>> {
            panic!("copy preflight must not reload the app")
        }
        fn diagnose(
            &self,
            _apps: &'static [session::App],
        ) -> session::BoxFuture<'_, session::Result<session::Diagnosis>> {
            panic!("copy preflight must not diagnose a login")
        }
    }

    #[tokio::test]
    async fn library_copy_preflight_reads_only_exact_items_and_honors_cancel() {
        use std::{cell::RefCell, future::ready};
        for cancel_after_source in [false, true] {
            let (parent, source, dest, _, _) = fixture();
            let cancelled = AtomicBool::new(false);
            let observed = RefCell::new(Vec::new());
            let result = prepare_from_reads(
                &parent,
                &source,
                &dest,
                || !cancelled.load(Ordering::Acquire),
                |target| {
                    observed.borrow_mut().push((
                        target.drive,
                        target.parent,
                        target.item,
                        target.name,
                        target.kind,
                    ));
                    if cancel_after_source {
                        cancelled.store(true, Ordering::Release);
                    }
                    ready(Ok(ORIGIN.to_owned()))
                },
            )
            .await
            .unwrap();
            assert_eq!(result.is_none(), cancel_after_source);
            let observed = observed.into_inner();
            assert_eq!(observed.len(), if cancel_after_source { 1 } else { 2 });
            assert_eq!(
                (observed[0].0, observed[0].1, observed[0].2, observed[0].3),
                ("b!drive", "parent", "source", "Report.docx")
            );
            assert!(
                observed[0].4
                    == CopyItemKind::ListedFile {
                        size: 42,
                        e_tag: source.e_tag.as_deref().unwrap()
                    }
            );
            if !cancel_after_source {
                assert_eq!(
                    (observed[1].0, observed[1].1, observed[1].2, observed[1].3),
                    ("b!drive", "parent", "folder", dest.name.as_str())
                );
                assert!(
                    observed[1].4
                        == CopyItemKind::ListedFolder {
                            e_tag: dest.e_tag.as_deref().unwrap()
                        }
                );
            }
        }
        let (parent, source, dest, _, _) = fixture();
        let observed = RefCell::new(0);
        let result = prepare_from_reads(
            &parent,
            &source,
            &dest,
            || true,
            |_| {
                *observed.borrow_mut() += 1;
                ready(Err(CopyReadError::Changed))
            },
        )
        .await;
        assert!(matches!(result, Err(Error::LibraryItemChanged)));
        assert_eq!(*observed.borrow(), 1);
    }
    #[tokio::test]
    async fn library_copy_preflight_stale_session_stops_before_destination() {
        use std::{cell::Cell, future::ready};
        let (parent, source, dest, _, _) = fixture();
        let cancelled = AtomicBool::new(false);
        let mut tab = session::TabChannel::new(false);
        let session = session::Session::with_transport(
            std::sync::Arc::new(ReadTab(tab.control.clone())),
            session::SessionConfig {
                native_http: false,
                apps: &[session::App::Teams],
                ..session::SessionConfig::default()
            },
        )
        .await
        .unwrap();
        let graph = Graph::new(session.clone());
        let key = session.cache_key();
        assert_eq!(
            graph
                .copy_library_file_once(&parent, &source, &dest, key, &cancelled)
                .await
                .unwrap(),
            LibraryCopyOutcome::NotSubmitted
        );
        assert!(
            graph
                .prepare_library_copy(&parent, &source, &dest, key, &cancelled)
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            tab.commands.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        let observed = Cell::new(0);
        let result = prepare_from_reads(
            &parent,
            &source,
            &dest,
            || session.cache_key() == key,
            |_target| {
                observed.set(observed.get() + 1);
                session.end_token_cooldowns();
                ready(Ok(ORIGIN.to_owned()))
            },
        )
        .await
        .unwrap();
        assert!(result.is_none());
        assert_eq!(observed.get(), 1);
        assert!(matches!(
            tab.commands.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn library_copy_observation_verifies_exact_graph_id_not_resource_location() {
        use std::future::ready;
        for exact in [true, false] {
            let preparation = prepared();
            let observed = std::cell::Cell::new(0);
            let outcome=observe_copy(
                &preparation,Instant::now()+Duration::from_secs(4),instant_limits(1),||true,None,
                ||ready(report(202,json!({"status":"completed","resourceId":"new-id","resourceLocation":"https://bad.invalid/wrong"}))),
                |id|{
                    observed.set(observed.get()+1);
                    let target=preparation.result_expectation(&id).unwrap();
                    assert_eq!((target.drive,target.parent,target.item,target.name),("b!drive","folder","new-id","Report.docx"));
                    assert!(target.kind==CopyItemKind::ResultFile{size:42});
                    ready(exact)
                }
            ).await;
            assert_eq!(observed.get(), 1);
            assert_eq!(
                outcome,
                if exact {
                    LibraryCopyOutcome::Verified("new-id".into())
                } else {
                    LibraryCopyOutcome::Unconfirmed
                }
            );
        }
    }
}
