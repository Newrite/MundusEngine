//! Read-only terrain allocation snapshot for a requested diagnostic frame.
use super::{Allocation, Buffer, TerrainLod, TerrainStream};
use bevy::prelude::*;
use serde::Serialize;

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Address {
    pub kind: &'static str,
    pub coord: [u32; 2],
    pub level: Option<u32>,
    pub stitch_mask: u32,
}

pub(super) enum Residency {
    Bound(Entity, bool),
    Resident,
}

#[derive(Serialize)]
pub(crate) struct Page {
    pub address: Address,
    pub state: &'static str,
    pub entity: Option<u64>,
    pub mesh: String,
    pub material: String,
    pub samples: String,
    pub generation: u64,
    pub edit_epoch: u64,
    pub packed_digest: Option<String>,
    pub gpu_bytes: u64,
    pub indices_per_draw: u32,
}

impl Page {
    pub(super) fn resident(
        address: Address,
        residency: Residency,
        buffer: &Buffer,
        generation: u64,
        edit_epoch: u64,
        gpu_bytes: u64,
        digest: Option<[u8; 32]>,
    ) -> Self {
        use crate::geometry::handle_text;

        let (state, entity) = match residency {
            Residency::Bound(entity, visible) => (
                if visible {
                    "bound_visible"
                } else {
                    "bound_hidden"
                },
                Some(entity.to_bits()),
            ),
            Residency::Resident => ("resident_unbound", None),
        };
        Self {
            address,
            state,
            entity,
            generation,
            edit_epoch,
            gpu_bytes,
            mesh: handle_text(buffer.geometry.handle.id()),
            material: handle_text(buffer.material.id()),
            samples: handle_text(buffer.samples.id()),
            packed_digest: digest
                .map(|digest| digest.iter().map(|byte| format!("{byte:02x}")).collect()),
            indices_per_draw: buffer.geometry.indices,
        }
    }

    fn near(allocation: &Allocation, residency: Residency) -> Self {
        let request = &allocation.request;
        let kind = match request.lod {
            TerrainLod::Coarse => "coarse",
            TerrainLod::Fine => "fine",
        };
        Self::resident(
            Address {
                kind,
                coord: request.coord,
                level: None,
                stitch_mask: 0,
            },
            residency,
            &allocation.buffers.surface,
            request.generation,
            request.edit_epoch,
            request.cost.gpu,
            request.digest,
        )
    }
}

#[derive(Default, Serialize)]
pub(crate) struct Snapshot {
    pub active_overview_generation: Option<u64>,
    pub pending_pages: Vec<PendingPage>,
    pub room_exists: bool,
    pub device_recovering: bool,
    pub desired_center: Option<[u32; 2]>,
    pub requested_core_cells: Vec<[u32; 2]>,
    pub pages: Vec<Page>,
}

#[derive(Serialize)]
pub(crate) struct PendingPage {
    coord: [u32; 2],
    detail: &'static str,
    generation: u64,
    stage: &'static str,
}

impl TerrainStream {
    pub(crate) fn diagnostic_pages(&self, space: &str) -> Snapshot {
        let Some(room) = self.rooms.get(space) else {
            return Snapshot::default();
        };
        let mut pages = Vec::new();
        for page in room.pages.values() {
            let bound = Residency::Bound(page.entity, page.visible);
            if let Some(fine) = &page.fine {
                pages.push(Page::near(&page.coarse, Residency::Resident));
                pages.push(Page::near(&fine.allocation, bound));
            } else {
                pages.push(Page::near(&page.coarse, bound));
            }
        }
        pages.extend(
            room.dormant
                .values()
                .map(|page| Page::near(&page.allocation, Residency::Resident)),
        );
        self.overview.diagnostic_pages(space, &mut pages);
        Snapshot {
            active_overview_generation: self.overview.diagnostic_generation(space),
            pending_pages: self
                .job
                .iter()
                .chain(self.coarse_jobs.iter())
                .filter(|job| job.request.space.as_ref() == space && !job.stale)
                .map(|job| PendingPage {
                    coord: job.request.coord,
                    detail: match job.request.lod {
                        TerrainLod::Coarse => "coarse",
                        TerrainLod::Fine => "fine",
                    },
                    generation: job.request.generation,
                    stage: match job.stage {
                        super::Stage::Reading(_) => "reading",
                        super::Stage::Uploading { ready: false, .. } => "uploading",
                        super::Stage::Uploading { ready: true, .. } => "gpu_confirmed_unpublished",
                    },
                })
                .collect(),
            room_exists: true,
            device_recovering: room.recovering_device,
            desired_center: room.target,
            requested_core_cells: [room.cores.first, room.cores.second]
                .into_iter()
                .flatten()
                .collect(),
            pages,
        }
    }
}
