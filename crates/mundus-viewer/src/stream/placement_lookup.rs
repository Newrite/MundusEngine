use super::Stream;
use crate::memory;
use bevy::tasks::{IoTaskPool, Task, block_on, poll_once};
use mundus_records::{Lookup, PlacementKey, SchemaId, Snapshot};
use mundus_world::{KeyedPlacementLookup, PlacementLookupResult, WorldError};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

mod probe;
pub(crate) use probe::{error_record, keyed_reply_record, run as probe};
pub(crate) mod lifecycle;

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

struct Pending<T> {
    task: Task<Result<T, WorldError>>,
    admission: Arc<Admission>,
}

#[derive(Debug)]
pub(crate) enum PlacementLookupError {
    IndexUnavailable,
    WrongWorld,
    WrongType { schema: SchemaId },
    Preparation(Arc<WorldError>),
    JobsFull,
    HostBudget { required_bytes: u64 },
    Read(WorldError),
    StaleSnapshot,
}

pub(crate) struct PlacementLookupTicket {
    pending: Option<Pending<PlacementLookupResult>>,
    authority: [u8; 32],
    read_bound: u64,
    host_grant: u64,
}

pub(crate) struct KeyedPlacementLookupTicket {
    state: Option<KeyedLookupState>,
}

enum KeyedLookupState {
    Pending(Pending<KeyedPlacementLookup>),
    Missing(Arc<Session>),
    WrongType(Arc<Session>, SchemaId),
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
        let request = request.into_owned();
        let pending =
            self.start_placement_read(memory, host_grant, move || request.read(max_read_bytes))?;
        Ok(PlacementLookupTicket {
            pending: Some(pending),
            authority: selected.authority,
            read_bound,
            host_grant,
        })
    }

    pub(crate) fn request_placement_key_lookup(
        &self,
        memory: &memory::Memory,
        key: &PlacementKey,
        max_read_bytes: u64,
        records: Option<&Snapshot>,
    ) -> Result<KeyedPlacementLookupTicket, PlacementLookupError> {
        let record = records.and_then(|snapshot| match snapshot.outcome(key.as_record_key()) {
            Lookup::Found(winner) | Lookup::Removed(winner) => Some(winner.schema.clone()),
            Lookup::Missing => None,
        });
        let state = match (record, &self.keyed_placements) {
            (Some(schema), _) => {
                KeyedLookupState::WrongType(Arc::clone(&self.placement_lookup_session), schema)
            }
            (None, Some(source)) => {
                let locator = Arc::clone(&source.locator);
                let budget = locator.lookup_budget(key);
                let key = key.clone();
                let pending = self.start_placement_read(memory, budget.host_grant, move || {
                    locator.lookup(&key, max_read_bytes)
                })?;
                KeyedLookupState::Pending(pending)
            }
            (None, None) => KeyedLookupState::Missing(Arc::clone(&self.placement_lookup_session)),
        };
        Ok(KeyedPlacementLookupTicket { state: Some(state) })
    }

    fn start_placement_read<T: Send + 'static>(
        &self,
        memory: &memory::Memory,
        host_grant: u64,
        read: impl FnOnce() -> Result<T, WorldError> + Send + 'static,
    ) -> Result<Pending<T>, PlacementLookupError> {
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
        let admission = Arc::new(Admission {
            _lease: lease,
            slot,
        });
        let worker_admission = Arc::clone(&admission);
        let task = IoTaskPool::get().spawn(async move {
            let _admission = worker_admission;
            read()
        });
        Ok(Pending { task, admission })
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
        let result = self.pending.as_mut()?.poll(stream)?;
        self.pending = None;
        Some(result.map(|result| PlacementLookupReply {
            result,
            authority: self.authority,
            read_bound: self.read_bound,
            host_grant: self.host_grant,
        }))
    }
}

impl<T: Send + 'static> Pending<T> {
    fn poll(&mut self, stream: &Stream) -> Option<Result<T, PlacementLookupError>> {
        if !Arc::ptr_eq(&self.admission.slot.0, &stream.placement_lookup_session) {
            return Some(Err(PlacementLookupError::StaleSnapshot));
        }
        block_on(poll_once(&mut self.task)).map(|result| result.map_err(PlacementLookupError::Read))
    }
}

impl KeyedPlacementLookupTicket {
    pub(crate) fn poll(
        &mut self,
        stream: &Stream,
    ) -> Option<Result<KeyedPlacementLookup, PlacementLookupError>> {
        let result = match self.state.as_mut()? {
            KeyedLookupState::Pending(pending) => pending.poll(stream)?,
            KeyedLookupState::Missing(session) => {
                if Arc::ptr_eq(session, &stream.placement_lookup_session) {
                    Ok(KeyedPlacementLookup::missing())
                } else {
                    Err(PlacementLookupError::StaleSnapshot)
                }
            }
            KeyedLookupState::WrongType(session, schema) => {
                if Arc::ptr_eq(session, &stream.placement_lookup_session) {
                    Err(PlacementLookupError::WrongType {
                        schema: schema.clone(),
                    })
                } else {
                    Err(PlacementLookupError::StaleSnapshot)
                }
            }
        };
        self.state = None;
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::app::App;
    use mundus_vfs::Vfs;
    use mundus_world::KeyedPlacementLookupOutcome;
    use std::time::Duration;

    #[test]
    fn no_active_keyed_sections_returns_missing_but_fences_an_old_session() {
        let assets = Arc::new(Vfs::new(Vec::new()));
        let stream = Stream::new(Arc::clone(&assets), Duration::ZERO);
        let next = Stream::new(assets, Duration::ZERO);
        let key = "test.package:0x1".parse().unwrap();
        let mut app = App::new();
        memory::install(&mut app, Default::default());
        let memory = app.world().resource::<memory::Memory>();
        let mut current = stream
            .request_placement_key_lookup(memory, &key, 0, None)
            .unwrap();
        assert_eq!(
            current.poll(&stream).unwrap().unwrap().outcome,
            KeyedPlacementLookupOutcome::Missing
        );
        assert!(current.poll(&stream).is_none());
        let mut stale = stream
            .request_placement_key_lookup(memory, &key, 0, None)
            .unwrap();
        assert!(matches!(
            stale.poll(&next),
            Some(Err(PlacementLookupError::StaleSnapshot))
        ));
        assert!(stale.poll(&next).is_none());
    }

    #[test]
    fn a_records_definition_is_typed_without_opening_a_locator() {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let assets = Arc::new(Vfs::new(vec![mundus_vfs::Mount::loose(&source).unwrap()]));
        let records = mundus_records::storage::RecordStore::open_for_cooking(
            &assets,
            &mundus_cook::records::registry().unwrap(),
        )
        .unwrap()
        .unwrap();
        let stream = Stream::new(assets, Duration::ZERO);
        let key = "mundus.base:0x10".parse().unwrap();
        let mut app = App::new();
        memory::install(&mut app, Default::default());
        let memory = app.world().resource::<memory::Memory>();
        let mut ticket = stream
            .request_placement_key_lookup(memory, &key, 0, Some(records.snapshot()))
            .unwrap();
        assert!(matches!(
            ticket.poll(&stream),
            Some(Err(PlacementLookupError::WrongType { schema }))
                if schema.as_str() == mundus_world::records_native::BASE_OBJECT_SCHEMA
        ));
    }
}
