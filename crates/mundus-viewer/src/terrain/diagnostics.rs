//! Read-only terrain allocation snapshot for a requested diagnostic frame.
use super::{Allocation, Buffer, Request, TerrainLod, TerrainStream};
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
    pub world_bounds: [[f32; 3]; 2],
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
            world_bounds: [
                buffer.bounds.min().to_array(),
                buffer.bounds.max().to_array(),
            ],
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
    edit_epoch: u64,
    coarse_generation: Option<u64>,
    stage: &'static str,
}

impl PendingPage {
    pub(crate) fn refinement_label(&self) -> String {
        let stage = match self.stage {
            "reading" => "reading",
            "uploading" => "uploading",
            _ => "GPU confirmed, awaiting publish",
        };
        format!("fine successor {stage} · generation {}", self.generation)
    }

    pub(crate) fn refinement_key(&self) -> Option<([u32; 2], u64)> {
        self.coarse_generation.map(|generation| (self.coord, generation))
    }

    pub(crate) fn refines(&self, page: &Page) -> bool {
        page.address.kind == "coarse"
            && self.refinement_key() == Some((page.address.coord, page.generation))
    }
}

fn refined_coarse_generation(fine: &Request, coarse: &Request) -> Option<u64> {
    // The ordinary fine route uses edit epoch zero, including after an edit
    // published the current coarse owner. Room::wants governs edit validity.
    (fine.lod == TerrainLod::Fine
        && coarse.lod == TerrainLod::Coarse
        && fine.coord == coarse.coord
        && fine.root == coarse.root
        && fine.revision == coarse.revision
        && fine.generation > coarse.generation)
        .then_some(coarse.generation)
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
                .filter(|job| {
                    job.request.space.as_ref() == space && !job.stale && self.wants_job(job)
                })
                .map(|job| PendingPage {
                    coord: job.request.coord,
                    detail: match job.request.lod {
                        TerrainLod::Coarse => "coarse",
                        TerrainLod::Fine => "fine",
                    },
                    generation: job.request.generation,
                    edit_epoch: job.request.edit_epoch,
                    coarse_generation: room.page(job.request.coord).and_then(|page| {
                        refined_coarse_generation(&job.request, &page.coarse.request)
                    }),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_current_finer_successor_matches_the_coarse_binding() {
        let page = Page {
            address: Address {
                kind: "coarse",
                coord: [66, 80],
                level: None,
                stitch_mask: 0,
            },
            state: "bound_visible",
            entity: Some(12),
            mesh: String::new(),
            material: String::new(),
            samples: String::new(),
            generation: 4,
            edit_epoch: 2,
            packed_digest: None,
            gpu_bytes: 0,
            indices_per_draw: 3,
            world_bounds: [[0.; 3], [1.; 3]],
        };
        let coarse = Request {
            digest: None,
            space: "coastal-highlands".into(),
            root: Entity::PLACEHOLDER,
            revision: 3,
            generation: page.generation,
            edit_epoch: page.edit_epoch,
            coord: page.address.coord,
            lod: TerrainLod::Coarse,
            view: "main",
            cost: Default::default(),
        };
        let mut fine = Request {
            generation: 5,
            edit_epoch: 0,
            lod: TerrainLod::Fine,
            ..coarse.clone()
        };
        let pending = PendingPage {
            coord: fine.coord,
            detail: "fine",
            generation: fine.generation,
            edit_epoch: fine.edit_epoch,
            coarse_generation: refined_coarse_generation(&fine, &coarse),
            stage: "uploading",
        };
        assert!(pending.refines(&page));
        let newer = Page { generation: 6, ..page };
        assert!(!pending.refines(&newer));
        fine.coord = [66, 81];
        assert_eq!(refined_coarse_generation(&fine, &coarse), None);
        fine.coord = coarse.coord;
        fine.generation = coarse.generation;
        assert_eq!(refined_coarse_generation(&fine, &coarse), None);
        fine.generation = 5;
        fine.revision += 1;
        assert_eq!(refined_coarse_generation(&fine, &coarse), None);
    }
}
