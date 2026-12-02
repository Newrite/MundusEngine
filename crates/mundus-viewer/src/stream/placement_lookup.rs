use super::Stream;
use crate::memory;
use bevy::tasks::{IoTaskPool, Task, block_on, poll_once};
use mundus_world::{PlacementLookupResult, WorldError};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

mod probe;
pub(crate) use probe::run as probe;

#[derive(Default)]
pub(super) struct Session {
    outstanding: AtomicUsize,
}

struct Slot(Arc<Session>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.outstanding.fetch_sub(1, Relaxed);
    }
}

struct Admission {
    // Both the worker and ticket own this admission. A finished but uncollected
    // result stays charged, as does a blocking read after its ticket is dropped.
    _lease: memory::Lease,
    slot: Slot,
}

struct Pending {
    task: Task<Result<PlacementLookupResult, WorldError>>,
    admission: Arc<Admission>,
}

#[derive(Debug)]
pub(crate) enum PlacementLookupError {
    IndexUnavailable,
    WrongWorld,
    Preparation(Arc<WorldError>),
    JobsFull,
    HostBudget { required_bytes: u64 },
    Read(WorldError),
    StaleSnapshot,
}

pub(crate) struct PlacementLookupTicket {
    pending: Option<Pending>,
    authority: [u8; 32],
    read_bound: u64,
    host_grant: u64,
}

pub(crate) struct PlacementLookupReply {
    pub(crate) result: PlacementLookupResult,
    pub(crate) authority: [u8; 32],
    read_bound: u64,
    host_grant: u64,
}

impl Stream {
    /// Resolve within the room's effective packed snapshot, without requesting room residency.
    /// The caller can keep polling its ticket on later frames or drop it to abandon the result.
    pub(crate) fn request_placement_lookup(
        &self,
        memory: &memory::Memory,
        world: &str,
        space: &str,
        id: &str,
        max_read_bytes: u64,
    ) -> Result<PlacementLookupTicket, PlacementLookupError> {
        let selected = self
            .effective_placements
            .as_ref()
            .and_then(|sources| sources.get(space))
            .ok_or(PlacementLookupError::IndexUnavailable)?;
        if selected.pages.source().1.id != world {
            return Err(PlacementLookupError::WrongWorld);
        }
        let lookup = selected
            .lookup
            .as_ref()
            .map_err(|error| PlacementLookupError::Preparation(Arc::clone(error)))?
            .as_ref()
            .ok_or(PlacementLookupError::IndexUnavailable)?;
        let request = lookup.prepare(id).map_err(PlacementLookupError::Read)?;
        let read_bound = request.read_bound();
        let host_grant = request.working_memory_bound();
        let session = &self.placement_lookup_session;
        session
            .outstanding
            .try_update(Relaxed, Relaxed, |active| {
                (active < self.placement_page_jobs).then_some(active + 1)
            })
            .map_err(|_| PlacementLookupError::JobsFull)?;
        let slot = Slot(Arc::clone(session));
        let lease = memory
            .account(
                memory::Consumer::StaticModel,
                memory::BackingKind::Dedicated,
            )
            .reserve_staged(0, host_grant, 0)
            .ok_or(PlacementLookupError::HostBudget {
                required_bytes: host_grant,
            })?;
        let request = request.into_owned();
        let admission = Arc::new(Admission {
            _lease: lease,
            slot,
        });
        let worker_admission = Arc::clone(&admission);
        let task = IoTaskPool::get().spawn(async move {
            let _admission = worker_admission;
            request.read(max_read_bytes)
        });
        Ok(PlacementLookupTicket {
            pending: Some(Pending { task, admission }),
            authority: selected.authority,
            read_bound,
            host_grant,
        })
    }
}

impl PlacementLookupTicket {
    #[cfg(test)]
    pub(crate) fn is_finished(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.task.is_finished())
    }

    /// Return once on completion. A result from a withdrawn session is always stale,
    /// including when a new session installs byte-identical content.
    pub(crate) fn poll(
        &mut self,
        stream: &Stream,
    ) -> Option<Result<PlacementLookupReply, PlacementLookupError>> {
        let pending = self.pending.as_mut()?;
        if !Arc::ptr_eq(&pending.admission.slot.0, &stream.placement_lookup_session) {
            self.pending = None;
            return Some(Err(PlacementLookupError::StaleSnapshot));
        }
        let result = block_on(poll_once(&mut pending.task))?;
        self.pending = None;
        Some(
            result
                .map(|result| PlacementLookupReply {
                    result,
                    authority: self.authority,
                    read_bound: self.read_bound,
                    host_grant: self.host_grant,
                })
                .map_err(PlacementLookupError::Read),
        )
    }
}
