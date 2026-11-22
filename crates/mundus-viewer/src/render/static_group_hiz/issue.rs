//! Join actual indexed subdraws to the existing mapped private argument buffer.
use super::*;
use bevy::render::render_resource::BufferId;
use std::sync::{OnceLock, atomic::AtomicU32};

#[derive(Resource)]
pub(super) struct Target(pub crate::config::MeshLodSelection);

struct Linked {
    buffer: BufferId,
    rows: Arc<Vec<Receipt>>,
    hits: Box<[AtomicU32]>,
}

pub(super) struct Sample {
    pub(super) mesh: Option<AssetId<Mesh>>,
    linked: OnceLock<Linked>,
    direct: AtomicU64,
    direct_instances: AtomicU64,
    direct_triangles: AtomicU64,
    indirect: AtomicU64,
    unmatched: AtomicU64,
}

impl Sample {
    pub(super) fn new(mesh: Option<AssetId<Mesh>>) -> Self {
        Self {
            mesh,
            linked: default(),
            direct: default(),
            direct_instances: default(),
            direct_triangles: default(),
            indirect: default(),
            unmatched: default(),
        }
    }

    pub(super) fn link(&self, id: BufferId, rows: Arc<Vec<Receipt>>) {
        // The single current deferred eye publishes one private argument stream.
        // A second allocation cannot borrow this receipt's authority.
        let hits = (0..rows.len()).map(|_| AtomicU32::new(0)).collect();
        let _ = self.linked.set(Linked {
            buffer: id,
            rows,
            hits,
        });
    }

    pub(super) fn hits(&self, buffer: BufferId) -> Option<&[AtomicU32]> {
        self.linked
            .get()
            .filter(|l| l.buffer == buffer)
            .map(|l| &*l.hits)
    }

    pub(super) fn record(&self, indices: u32, instances: u32, args: Option<(BufferId, u64)>) {
        let Some((id, offset)) = args else {
            self.direct.fetch_add(1, Relaxed);
            self.direct_instances.fetch_add(instances.into(), Relaxed);
            self.direct_triangles
                .fetch_add(u64::from(indices / 3) * u64::from(instances), Relaxed);
            return;
        };
        self.indirect.fetch_add(1, Relaxed);
        if let Some(linked) = self.linked.get()
            && linked.buffer == id
            && offset.is_multiple_of(20)
            && let Ok(slot) = usize::try_from(offset / 20)
            && let Some(row) = linked.rows.get(slot)
            && row.command[0] == indices
            && row.command[1] == instances
        {
            linked.hits[slot].fetch_add(1, Relaxed);
        } else {
            self.unmatched.fetch_add(1, Relaxed);
        }
    }

    pub(super) fn report(&self, frame: u64, row: u64, eye: Entity, target: &Target) {
        info!(
            "deferred mask issued mesh_frame={frame} flight_row={row} eye={eye:?} mesh={} lod={} asset={:?} direct_subdraws={} direct_instances={} direct_triangles={} indirect_subdraws={} unmatched_subdraws={} readback_linked={}",
            target.0.mesh_id,
            target.0.level,
            self.mesh,
            self.direct.load(Relaxed),
            self.direct_instances.load(Relaxed),
            self.direct_triangles.load(Relaxed),
            self.indirect.load(Relaxed),
            self.unmatched.load(Relaxed),
            self.linked.get().is_some()
        );
    }
}

#[derive(Default)]
pub(super) struct Mapped {
    subdraws: u64,
    zero_subdraws: u64,
    instances: u64,
    triangles: u64,
    invalid_subdraws: u64,
}

impl Mapped {
    pub(super) fn record(&mut self, receipt: &Receipt, args: [u32; 5], occurrences: u32) {
        let n = u64::from(occurrences);
        if n == 0 {
            return;
        }
        if !receipt.valid(args) {
            self.invalid_subdraws += n;
            return;
        }
        self.subdraws += n;
        self.zero_subdraws += if args[1] == 0 { n } else { 0 };
        let instances = n * u64::from(args[1]);
        self.instances += instances;
        self.triangles += instances * u64::from(args[0] / 3);
    }

    pub(super) fn report(&self, frame: u64, row: u64) {
        info!(
            "deferred mask mapped mesh_frame={frame} flight_row={row} valid_subdraws={} zero_subdraws={} indirect_instances={} indirect_triangles={} invalid_subdraws={}",
            self.subdraws,
            self.zero_subdraws,
            self.instances,
            self.triangles,
            self.invalid_subdraws
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_subdraws_join_only_the_current_buffer_offset_and_shape() {
        let sample = Sample::new(Some(AssetId::default()));
        let id = BufferId::new();
        let rows = Arc::new(vec![Receipt {
            command: [18, 7, 24, 0, 9],
            phases: default(),
        }]);
        sample.link(id, rows.clone());
        for args in [
            None,
            Some((id, 0)),
            Some((id, 0)),
            Some((BufferId::new(), 0)),
            Some((id, 1)),
            Some((id, 20)),
        ] {
            sample.record(18, 7, args);
        }
        sample.record(18, 4, Some((id, 0)));
        assert_eq!(sample.direct_triangles.load(Relaxed), 42);
        assert_eq!(sample.indirect.load(Relaxed), 6);
        assert_eq!(sample.unmatched.load(Relaxed), 4);
        let mut mapped = Mapped::default();
        let hits = sample.hits(id).unwrap()[0].load(Relaxed);
        assert!(sample.hits(BufferId::new()).is_none());
        mapped.record(&rows[0], [18, 0, 24, 0, 9], hits);
        mapped.record(&rows[0], [18, 7, 24, 0, 9], hits);
        mapped.record(&rows[0], [18, 7, 24, 0, 11], hits);
        assert_eq!(
            (
                mapped.subdraws,
                mapped.zero_subdraws,
                mapped.instances,
                mapped.triangles,
                mapped.invalid_subdraws
            ),
            (4, 2, 14, 84, 2)
        );
    }
}
