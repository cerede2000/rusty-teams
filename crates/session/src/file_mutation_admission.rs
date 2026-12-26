//! Local file-mutation admission for a future exclusive folder import.
//!
//! This is an in-process reservation, not a server-side lock, and is not
//! connected to product callers yet. Ordinary file mutations may overlap as
//! they do today. A folder import may start only when no ordinary lease exists;
//! ordinary mutations must then be refused while the exclusive lease lives.
//! The future integration must acquire ordinary leases around complete logical
//! operations (not just individual HTTP requests) and cover all native/page
//! file mutation paths, including anonymous upload chunks and cleanup.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FileAdmissionError {
    Busy,
    Unavailable,
}

#[derive(Default)]
struct AdmissionState {
    ordinary: usize,
    import: Option<Arc<()>>,
    failed: bool,
}

/// Clones share local admission. Independent gates never authorize one
/// another. No token, URL, file path, bytes or tenant identifiers are stored.
#[derive(Clone, Default)]
pub(crate) struct FileMutationAdmission {
    state: Arc<Mutex<AdmissionState>>,
}

impl FileMutationAdmission {
    pub(crate) fn try_ordinary(&self) -> Result<OrdinaryFileLease, FileAdmissionError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| FileAdmissionError::Unavailable)?;
        if state.failed {
            return Err(FileAdmissionError::Unavailable);
        }
        if state.import.is_some() {
            return Err(FileAdmissionError::Busy);
        }
        state.ordinary = state
            .ordinary
            .checked_add(1)
            .ok_or(FileAdmissionError::Unavailable)?;
        Ok(OrdinaryFileLease {
            admission: self.clone(),
        })
    }

    pub(crate) fn try_import(&self) -> Result<FolderImportLease, FileAdmissionError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| FileAdmissionError::Unavailable)?;
        if state.failed {
            return Err(FileAdmissionError::Unavailable);
        }
        if state.ordinary != 0 || state.import.is_some() {
            return Err(FileAdmissionError::Busy);
        }
        let identity = Arc::new(());
        state.import = Some(identity.clone());
        Ok(FolderImportLease {
            admission: self.clone(),
            identity,
            cancelled: FolderImportCancellation(Arc::new(AtomicBool::new(false))),
        })
    }
}

/// Non-clone owning lease: retain it across the entire logical mutation,
/// including its preflight and any asynchronous completion/cleanup.
pub struct OrdinaryFileLease {
    admission: FileMutationAdmission,
}

impl Drop for OrdinaryFileLease {
    fn drop(&mut self) {
        if let Ok(mut state) = self.admission.state.lock() {
            if let Some(remaining) = state.ordinary.checked_sub(1) {
                state.ordinary = remaining;
            } else {
                // Invariant violation: fail closed rather than admit import.
                state.failed = true;
            }
        }
        // A poisoned mutex is already permanently unavailable to admission.
    }
}

/// Move this exclusive owner from the picker through completion; a
/// cancellation flag alone never releases admission while an outstanding
/// HTTP operation or native picker may still have work to finish.
pub(crate) struct FolderImportLease {
    admission: FileMutationAdmission,
    identity: Arc<()>,
    cancelled: FolderImportCancellation,
}

/// Monotonic cancel-only capability. It can be copied to an org/picker
/// owner without revealing a mutable flag or permitting a reset.
#[derive(Clone)]
pub(crate) struct FolderImportCancellation(Arc<AtomicBool>);

impl FolderImportCancellation {
    pub(crate) fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl FolderImportLease {
    pub(crate) fn cancellation(&self) -> FolderImportCancellation {
        self.cancelled.clone()
    }

    pub(crate) fn is_current(&self, admission: &FileMutationAdmission) -> bool {
        if !Arc::ptr_eq(&self.admission.state, &admission.state) || self.cancelled.is_cancelled() {
            return false;
        }
        self.admission.state.lock().ok().is_some_and(|state| {
            !state.failed
                && state.ordinary == 0
                && state
                    .import
                    .as_ref()
                    .is_some_and(|identity| Arc::ptr_eq(identity, &self.identity))
                && !self.cancelled.is_cancelled()
        })
    }
}

impl Drop for FolderImportLease {
    fn drop(&mut self) {
        self.cancelled.cancel();
        if let Ok(mut state) = self.admission.state.lock() {
            if state
                .import
                .as_ref()
                .is_some_and(|identity| Arc::ptr_eq(identity, &self.identity))
            {
                state.import = None;
            } else {
                // Do not accidentally release a different operation.
                state.failed = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn file_mutation_admission_allows_ordinary_overlap_and_exclusive_import_only_when_idle() {
        let gate = FileMutationAdmission::default();
        let other_view = gate.clone();
        let first = gate.try_ordinary().unwrap();
        let second = other_view.try_ordinary().unwrap();
        assert!(matches!(gate.try_import(), Err(FileAdmissionError::Busy)));
        drop(first);
        assert!(matches!(gate.try_import(), Err(FileAdmissionError::Busy)));
        drop(second);
        let import = gate.try_import().unwrap();
        assert!(import.is_current(&other_view));
        assert!(matches!(
            other_view.try_ordinary(),
            Err(FileAdmissionError::Busy)
        ));
        assert!(matches!(
            other_view.try_import(),
            Err(FileAdmissionError::Busy)
        ));
        drop(import);
        assert!(gate.try_ordinary().is_ok());
    }

    #[test]
    fn file_mutation_admission_cancel_does_not_release_exclusivity_or_authorize_foreign_gate() {
        let gate = FileMutationAdmission::default();
        let foreign = FileMutationAdmission::default();
        let import = gate.try_import().unwrap();
        assert!(!import.is_current(&foreign));
        assert!(foreign.try_import().is_ok());
        let cancel = import.cancellation();
        cancel.cancel();
        assert!(!import.is_current(&gate));
        assert!(matches!(gate.try_import(), Err(FileAdmissionError::Busy)));
        assert!(matches!(gate.try_ordinary(), Err(FileAdmissionError::Busy)));
        drop(import);
        assert!(cancel.is_cancelled());
        assert!(gate.try_import().is_ok());
    }

    #[test]
    fn file_mutation_admission_owner_moves_to_worker_without_accidental_release() {
        let gate = FileMutationAdmission::default();
        let import = gate.try_import().unwrap();
        let cancel = import.cancellation();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let worker_gate = gate.clone();
        let worker = thread::spawn(move || {
            assert!(import.is_current(&worker_gate));
            ready_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
            assert!(!import.is_current(&worker_gate));
            drop(import);
        });
        ready_rx.recv().unwrap();
        cancel.cancel();
        assert!(matches!(gate.try_ordinary(), Err(FileAdmissionError::Busy)));
        finish_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(gate.try_ordinary().is_ok());
    }

    #[test]
    fn file_mutation_admission_poisoned_state_fails_closed() {
        let gate = FileMutationAdmission::default();
        let other = gate.clone();
        assert!(
            thread::spawn(move || {
                let _guard = other.state.lock().unwrap();
                panic!("synthetic poison");
            })
            .join()
            .is_err()
        );
        assert!(matches!(
            gate.try_ordinary(),
            Err(FileAdmissionError::Unavailable)
        ));
        assert!(matches!(
            gate.try_import(),
            Err(FileAdmissionError::Unavailable)
        ));
    }
}
