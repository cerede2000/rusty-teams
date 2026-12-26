//! Pure create-only folder upload sequencing and per-item outcome ledger.
//!
//! No local reads, Graph calls, retries, deletion, or UI integration. A
//! future caller must obtain explicit current consent, stage the complete
//! verified local source, then use a separately verified strict remote
//! transport. A confirmed creation is an independently verified item, not
//! merely a successful HTTP status or an accepted operation.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::folder_upload_plan::{LocalFolderUploadKind, LocalFolderUploadPlan};

#[derive(Clone, PartialEq, Eq)]
pub struct RemoteUploadIdentity {
    pub drive_id: String,
    pub item_id: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CreateKind {
    Directory,
    File { size: u64 },
}

/// Frozen identity of a newly confirmed ordinary directory. A future
/// transport must re-read this entire chain before a descendant create.
/// The creation eTag is an observation, not an immutable directory revision:
/// adding one of our own children may legitimately change it.
#[derive(Clone)]
pub struct ConfirmedFolderIdentity {
    item: RemoteUploadIdentity,
    parent: RemoteUploadIdentity,
    name: String,
    creation_e_tag: String,
}
impl ConfirmedFolderIdentity {
    pub fn item(&self) -> &RemoteUploadIdentity {
        &self.item
    }
    pub fn parent(&self) -> &RemoteUploadIdentity {
        &self.parent
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn creation_e_tag(&self) -> &str {
        &self.creation_e_tag
    }
}

#[derive(Clone)]
pub struct FolderUploadStep {
    source_index: usize,
    parent: RemoteUploadIdentity,
    name: String,
    kind: CreateKind,
    ancestry: Vec<ConfirmedFolderIdentity>,
}
impl FolderUploadStep {
    pub fn source_index(&self) -> usize {
        self.source_index
    }
    pub fn parent(&self) -> &RemoteUploadIdentity {
        &self.parent
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn kind(&self) -> CreateKind {
        self.kind
    }
    pub fn ancestry(&self) -> &[ConfirmedFolderIdentity] {
        &self.ancestry
    }
}

pub struct VerifiedFolderCreation {
    pub item: RemoteUploadIdentity,
    pub parent_item_id: String,
    pub name: String,
    pub kind: CreateKind,
    pub e_tag: String,
}

/// These statuses come from the strict transport contract. An interrupted,
/// malformed, or ambiguous post-dispatch result is never Confirmed.
pub enum FolderUploadOutcome {
    Verified(VerifiedFolderCreation),
    Conflict,
    Denied,
    NotSubmitted,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderUploadItemStatus {
    NotAttempted,
    Pending,
    Confirmed,
    Conflict,
    Denied,
    NotSubmitted,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderUploadStop {
    Cancelled,
    Conflict,
    Denied,
    NotSubmitted,
    Unconfirmed,
    InvalidSequence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderUploadLedgerError {
    InvalidDestination,
    InvalidSequence,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FolderUploadCounts {
    pub confirmed_directories: usize,
    pub confirmed_files: usize,
    pub not_attempted: usize,
    pub unconfirmed: usize,
    pub conflicts: usize,
    pub denied: usize,
    pub not_submitted: usize,
    pub pending: usize,
}

/// One-way sequence; never calls an existing-item update or automatic
/// conflict-resolution operation. Confirmed objects are retained if later
/// entries fail. The UI can use source indices to display relative names and
/// statuses without exposing server object identifiers or temporary links.
pub struct FolderUploadLedger<'a> {
    plan: &'a LocalFolderUploadPlan,
    destination: RemoteUploadIdentity,
    directories: HashMap<Vec<String>, ConfirmedFolderIdentity>,
    used_remote_ids: HashSet<String>,
    statuses: Vec<FolderUploadItemStatus>,
    next: usize,
    active: Option<FolderUploadStep>,
    stopped: Option<FolderUploadStop>,
}

impl fmt::Debug for FolderUploadLedger<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FolderUploadLedger")
            .field("counts", &self.counts())
            .field("stopped", &self.stopped)
            .finish()
    }
}

type Result<T> = std::result::Result<T, FolderUploadLedgerError>;

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'!' | b'_' | b'-'))
}

fn valid_tag(tag: &str) -> bool {
    !tag.trim().is_empty()
        && tag.trim() != "*"
        && tag.len() <= 1024
        && !tag.chars().any(char::is_control)
}

impl<'a> FolderUploadLedger<'a> {
    pub fn new(plan: &'a LocalFolderUploadPlan, destination: RemoteUploadIdentity) -> Result<Self> {
        if !valid_id(&destination.drive_id) || !valid_id(&destination.item_id) {
            return Err(FolderUploadLedgerError::InvalidDestination);
        }
        let used_remote_ids = HashSet::from([destination.item_id.clone()]);
        Ok(Self {
            plan,
            destination,
            directories: HashMap::new(),
            used_remote_ids,
            statuses: vec![FolderUploadItemStatus::NotAttempted; plan.entries().len()],
            next: 0,
            active: None,
            stopped: None,
        })
    }

    pub fn statuses(&self) -> &[FolderUploadItemStatus] {
        &self.statuses
    }
    pub fn stopped(&self) -> Option<FolderUploadStop> {
        self.stopped
    }
    pub fn complete(&self) -> bool {
        self.stopped.is_none()
            && self.active.is_none()
            && self.next == self.statuses.len()
            && self
                .statuses
                .iter()
                .all(|status| *status == FolderUploadItemStatus::Confirmed)
    }

    pub fn counts(&self) -> FolderUploadCounts {
        let mut counts = FolderUploadCounts::default();
        for (entry, status) in self.plan.entries().iter().zip(&self.statuses) {
            match status {
                FolderUploadItemStatus::Confirmed => {
                    if entry.kind == LocalFolderUploadKind::Directory {
                        counts.confirmed_directories += 1;
                    } else {
                        counts.confirmed_files += 1;
                    }
                }
                FolderUploadItemStatus::NotAttempted => counts.not_attempted += 1,
                FolderUploadItemStatus::Unconfirmed => counts.unconfirmed += 1,
                FolderUploadItemStatus::Conflict => counts.conflicts += 1,
                FolderUploadItemStatus::Denied => counts.denied += 1,
                FolderUploadItemStatus::NotSubmitted => counts.not_submitted += 1,
                FolderUploadItemStatus::Pending => counts.pending += 1,
            }
        }
        counts
    }

    fn invalidate(&mut self) {
        // A late duplicate result must not alter an already verified
        // complete or stopped report.
        if self.complete() || self.stopped.is_some() {
            return;
        }
        if let Some(active) = self.active.take() {
            self.statuses[active.source_index] = FolderUploadItemStatus::Unconfirmed;
        }
        if self.stopped.is_none() {
            self.stopped = Some(FolderUploadStop::InvalidSequence);
        }
    }

    /// Admit exactly one planned create. A second call while another create
    /// is outstanding poisons the sequence rather than making it replayable.
    pub fn begin_next(&mut self, cancelled: &AtomicBool) -> Result<Option<FolderUploadStep>> {
        if self.active.is_some() {
            self.invalidate();
            return Err(FolderUploadLedgerError::InvalidSequence);
        }
        if self.stopped.is_some() || self.next == self.statuses.len() {
            return Ok(None);
        }
        if cancelled.load(Ordering::Acquire) {
            self.stopped = Some(FolderUploadStop::Cancelled);
            return Ok(None);
        }
        let entry = &self.plan.entries()[self.next];
        let components = &entry.components;
        let mut parent = self.destination.clone();
        let mut ancestry = Vec::with_capacity(components.len().saturating_sub(1));
        for length in 1..components.len() {
            let Some(confirmed) = self.directories.get(&components[..length]) else {
                self.invalidate();
                return Err(FolderUploadLedgerError::InvalidSequence);
            };
            if confirmed.parent != parent || confirmed.name != components[length - 1] {
                self.invalidate();
                return Err(FolderUploadLedgerError::InvalidSequence);
            }
            parent = confirmed.item.clone();
            ancestry.push(confirmed.clone());
        }
        let kind = match entry.kind {
            LocalFolderUploadKind::Directory => CreateKind::Directory,
            LocalFolderUploadKind::RegularFile { size, .. } => CreateKind::File { size },
            LocalFolderUploadKind::Unsupported => {
                self.invalidate();
                return Err(FolderUploadLedgerError::InvalidSequence);
            }
        };
        let step = FolderUploadStep {
            source_index: self.next,
            parent,
            name: components.last().expect("validated plan").clone(),
            kind,
            ancestry,
        };
        self.statuses[self.next] = FolderUploadItemStatus::Pending;
        self.next += 1;
        self.active = Some(step.clone());
        Ok(Some(step))
    }

    /// Accept only the active entry's typed result. Any mismatching "success"
    /// means an uncertain write; no subsequent create can be admitted.
    pub fn finish(&mut self, index: usize, outcome: FolderUploadOutcome) -> Result<()> {
        if !self
            .active
            .as_ref()
            .is_some_and(|step| step.source_index == index)
        {
            self.invalidate();
            return Err(FolderUploadLedgerError::InvalidSequence);
        }
        let step = self.active.take().expect("checked active entry");
        let (status, stop) = match outcome {
            FolderUploadOutcome::Verified(created) => {
                if created.item.drive_id != step.parent.drive_id
                    || created.parent_item_id != step.parent.item_id
                    || !valid_id(&created.item.item_id)
                    || self.used_remote_ids.contains(&created.item.item_id)
                    || created.name != step.name
                    || created.kind != step.kind
                    || !valid_tag(&created.e_tag)
                {
                    (
                        FolderUploadItemStatus::Unconfirmed,
                        Some(FolderUploadStop::Unconfirmed),
                    )
                } else {
                    self.used_remote_ids.insert(created.item.item_id.clone());
                    if step.kind == CreateKind::Directory {
                        self.directories.insert(
                            self.plan.entries()[index].components.clone(),
                            ConfirmedFolderIdentity {
                                item: created.item,
                                parent: step.parent.clone(),
                                name: step.name.clone(),
                                creation_e_tag: created.e_tag,
                            },
                        );
                    }
                    (FolderUploadItemStatus::Confirmed, None)
                }
            }
            FolderUploadOutcome::Conflict => (
                FolderUploadItemStatus::Conflict,
                Some(FolderUploadStop::Conflict),
            ),
            FolderUploadOutcome::Denied => (
                FolderUploadItemStatus::Denied,
                Some(FolderUploadStop::Denied),
            ),
            FolderUploadOutcome::NotSubmitted => (
                FolderUploadItemStatus::NotSubmitted,
                Some(FolderUploadStop::NotSubmitted),
            ),
            FolderUploadOutcome::Unconfirmed => (
                FolderUploadItemStatus::Unconfirmed,
                Some(FolderUploadStop::Unconfirmed),
            ),
        };
        self.statuses[index] = status;
        self.stopped = stop;
        Ok(())
    }

    /// When no determinate result is available, cancellation of an admitted
    /// item is reported as unconfirmed, even if dispatch might not have
    /// happened. Never suggest it can be safely replayed.
    pub fn cancel(&mut self) {
        if self.complete() || self.stopped.is_some() {
            return;
        }
        if let Some(active) = self.active.take() {
            self.statuses[active.source_index] = FolderUploadItemStatus::Unconfirmed;
            self.stopped = Some(FolderUploadStop::Unconfirmed);
        } else {
            self.stopped = Some(FolderUploadStop::Cancelled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder_upload_plan::{
        LocalChangeStamp, LocalFingerprint, LocalFolderUploadCandidate, LocalObjectIdentity,
        SelectedLocalFolder,
    };

    fn plan() -> LocalFolderUploadPlan {
        let identity = |object| LocalObjectIdentity { volume: 1, object };
        let node = |object, components: &[&str], kind| LocalFolderUploadCandidate {
            components: components.iter().map(|name| name.to_string()).collect(),
            kind,
            fingerprint: Some(LocalFingerprint {
                identity: identity(object),
                stamp: LocalChangeStamp {
                    modified: 1,
                    changed: 1,
                },
            }),
            link_or_reparse: false,
            hidden_or_system: false,
            offline_or_placeholder: false,
        };
        LocalFolderUploadPlan::new(
            &SelectedLocalFolder {
                name: "Project".into(),
                identity: identity(1),
            },
            vec![
                node(1, &["Project"], LocalFolderUploadKind::Directory),
                node(2, &["Project", "A"], LocalFolderUploadKind::Directory),
                node(
                    3,
                    &["Project", "A", "Report"],
                    LocalFolderUploadKind::RegularFile {
                        size: 42,
                        hard_links: 1,
                    },
                ),
                node(4, &["Project", "B"], LocalFolderUploadKind::Directory),
            ],
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    fn destination() -> RemoteUploadIdentity {
        RemoteUploadIdentity {
            drive_id: "b!drive".into(),
            item_id: "parent".into(),
        }
    }
    fn verified(step: &FolderUploadStep, id: &str) -> VerifiedFolderCreation {
        VerifiedFolderCreation {
            item: RemoteUploadIdentity {
                drive_id: step.parent.drive_id.clone(),
                item_id: id.into(),
            },
            parent_item_id: step.parent.item_id.clone(),
            name: step.name.clone(),
            kind: step.kind,
            e_tag: "v1".into(),
        }
    }

    #[test]
    fn folder_upload_ledger_uses_only_confirmed_parent_ids_and_reports_exact_complete_counts() {
        let plan = plan();
        let cancel = AtomicBool::new(false);
        let mut ledger = FolderUploadLedger::new(&plan, destination()).unwrap();
        for (index, parent, id) in [
            (0, "parent", "newroot"),
            (1, "newroot", "newa"),
            (2, "newa", "newfile"),
            (3, "newroot", "newb"),
        ] {
            let step = ledger.begin_next(&cancel).unwrap().unwrap();
            assert_eq!(step.source_index, index);
            assert_eq!(step.parent.item_id, parent);
            let ancestors = step
                .ancestry()
                .iter()
                .map(|directory| directory.item().item_id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                ancestors,
                match index {
                    0 => vec![],
                    1 | 3 => vec!["newroot"],
                    2 => vec!["newroot", "newa"],
                    _ => unreachable!(),
                }
            );
            if let Some(first) = step.ancestry().first() {
                assert_eq!(first.parent().item_id, "parent");
                assert_eq!(first.name(), "Project");
                assert_eq!(first.creation_e_tag(), "v1");
            }
            ledger
                .finish(index, FolderUploadOutcome::Verified(verified(&step, id)))
                .unwrap();
        }
        assert!(ledger.complete());
        assert_eq!(
            ledger.counts(),
            FolderUploadCounts {
                confirmed_directories: 3,
                confirmed_files: 1,
                not_attempted: 0,
                unconfirmed: 0,
                ..Default::default()
            }
        );
        assert!(ledger.begin_next(&cancel).unwrap().is_none());
        assert!(ledger.finish(3, FolderUploadOutcome::Conflict).is_err());
        assert!(ledger.complete());
    }

    #[test]
    fn folder_upload_ledger_conflict_retains_confirmed_partial_tree_without_replay() {
        let plan = plan();
        let cancel = AtomicBool::new(false);
        let mut ledger = FolderUploadLedger::new(&plan, destination()).unwrap();
        let root = ledger.begin_next(&cancel).unwrap().unwrap();
        ledger
            .finish(0, FolderUploadOutcome::Verified(verified(&root, "newroot")))
            .unwrap();
        let next = ledger.begin_next(&cancel).unwrap().unwrap();
        assert_eq!(next.parent.item_id, "newroot");
        ledger.finish(1, FolderUploadOutcome::Conflict).unwrap();
        assert_eq!(ledger.stopped(), Some(FolderUploadStop::Conflict));
        assert_eq!(
            ledger.statuses(),
            &[
                FolderUploadItemStatus::Confirmed,
                FolderUploadItemStatus::Conflict,
                FolderUploadItemStatus::NotAttempted,
                FolderUploadItemStatus::NotAttempted
            ]
        );
        assert_eq!(ledger.counts().confirmed_directories, 1);
        assert_eq!(ledger.counts().conflicts, 1);
        assert_eq!(ledger.counts().not_attempted, 2);
        assert!(ledger.begin_next(&cancel).unwrap().is_none());
    }

    #[test]
    fn folder_upload_ledger_bad_identity_duplicate_or_mismatched_result_stops_unconfirmed() {
        let plan = plan();
        let cancel = AtomicBool::new(false);
        for case in 0..5 {
            let mut ledger = FolderUploadLedger::new(&plan, destination()).unwrap();
            let step = ledger.begin_next(&cancel).unwrap().unwrap();
            let mut created = verified(&step, "newroot");
            match case {
                0 => created.item.item_id = "parent".into(),
                1 => created.item.drive_id = "other".into(),
                2 => created.parent_item_id = "other".into(),
                3 => created.name = "Renamed".into(),
                _ => created.e_tag = "*".into(),
            }
            ledger
                .finish(0, FolderUploadOutcome::Verified(created))
                .unwrap();
            assert_eq!(ledger.stopped(), Some(FolderUploadStop::Unconfirmed));
            assert_eq!(ledger.counts().unconfirmed, 1);
            assert_eq!(ledger.counts().not_attempted, 3);
            assert!(ledger.begin_next(&cancel).unwrap().is_none());
        }
    }

    #[test]
    fn folder_upload_ledger_duplicate_confirmed_id_never_reuses_previous_folder() {
        let plan = plan();
        let cancel = AtomicBool::new(false);
        let mut ledger = FolderUploadLedger::new(&plan, destination()).unwrap();
        let root = ledger.begin_next(&cancel).unwrap().unwrap();
        ledger
            .finish(0, FolderUploadOutcome::Verified(verified(&root, "newroot")))
            .unwrap();
        let next = ledger.begin_next(&cancel).unwrap().unwrap();
        ledger
            .finish(1, FolderUploadOutcome::Verified(verified(&next, "newroot")))
            .unwrap();
        assert_eq!(ledger.statuses()[0], FolderUploadItemStatus::Confirmed);
        assert_eq!(ledger.statuses()[1], FolderUploadItemStatus::Unconfirmed);
        assert_eq!(ledger.stopped(), Some(FolderUploadStop::Unconfirmed));
        assert!(ledger.begin_next(&cancel).unwrap().is_none());
    }

    #[test]
    fn folder_upload_ledger_cancel_and_double_admission_never_retry() {
        let plan = plan();
        let cancel = AtomicBool::new(false);
        let mut ledger = FolderUploadLedger::new(&plan, destination()).unwrap();
        ledger.cancel();
        assert_eq!(ledger.stopped(), Some(FolderUploadStop::Cancelled));
        assert_eq!(ledger.counts().not_attempted, 4);
        let mut ledger = FolderUploadLedger::new(&plan, destination()).unwrap();
        let _step = ledger.begin_next(&cancel).unwrap().unwrap();
        ledger.cancel();
        assert_eq!(ledger.stopped(), Some(FolderUploadStop::Unconfirmed));
        assert_eq!(ledger.counts().unconfirmed, 1);
        assert!(ledger.begin_next(&cancel).unwrap().is_none());
        let mut ledger = FolderUploadLedger::new(&plan, destination()).unwrap();
        let _step = ledger.begin_next(&cancel).unwrap().unwrap();
        assert!(matches!(
            ledger.begin_next(&cancel),
            Err(FolderUploadLedgerError::InvalidSequence)
        ));
        assert_eq!(ledger.counts().unconfirmed, 1);
        assert!(ledger.begin_next(&cancel).unwrap().is_none());
    }
}
