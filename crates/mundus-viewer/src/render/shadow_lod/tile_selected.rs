//! Physical stock authority and ordered packed inputs for one private opaque tile arena.

use super::{
    tile_coverage::WorldBounds,
    tile_geometry::caster_instance,
    tile_payload::{SelectedPage, SelectedPages},
};
use crate::{
    geometry::{MeshStream, shadow::CookedMeshBounds},
    stream::{CookedShadowLease, CookedShadowPages},
};
use bevy::{pbr::WarmOpaqueShadowDraw, prelude::Entity, render::sync_world::MainEntity};
use mundus_world::{BaseAlpha, PlacementPageId, PlacementPages, Pose};
use std::sync::{Arc, Weak};

/// The observed item owns both covered entities. One arena carries the same scope from
/// I/O through GPU upload. Selecting it does not certify a current view or publish depth.
pub(super) struct SelectedOpaqueWriter {
    placements: Arc<PlacementPages>,
    page: Arc<SelectedPage>,
    root: Entity,
    draw_ordinal: usize,
    stock: WarmOpaqueShadowDraw,
    lease: Weak<CookedShadowLease>,
    source_mesh: CookedMeshBounds,
    effective_mesh: CookedMeshBounds,
}

impl SelectedOpaqueWriter {
    /// Capture one previously observed draw by its packed page and draw address.
    /// The packed reader independently verifies its ordinal/pose pairs before upload.
    pub fn capture(
        pages: &CookedShadowPages<'_>,
        page_id: PlacementPageId,
        draw_ordinal: usize,
        offsets: &[usize],
        stock: WarmOpaqueShadowDraw,
        geometry: &MeshStream,
        packet_limit: u64,
    ) -> Option<Self> {
        let placements = pages.placements();
        let page = pages.ready_page(page_id)?;
        if draw_ordinal >= page.certified_draw_count()? {
            return None;
        }
        let certified = page.certified_draw(draw_ordinal)?;
        let writer = certified.writer;
        let retained = writer.instances.as_ref()?;
        let poses = retained.upgrade()?;
        let observed = stock.observed_draw();
        if observed.entity != MainEntity::from(certified.entity)
            || Some(observed.mesh) != certified.mesh
            || observed.material != certified.material
            || !matches!(writer.alpha, BaseAlpha::Opaque {})
            || writer.pose != bevy::math::Affine3A::IDENTITY
            || !stock.matches_pose_owner(retained)
            || poses.len() != writer.members as usize
            || poses.len() < 2
            || observed.instances.len() != poses.len()
            || Self::bytes_for(poses.len())? > packet_limit
        {
            return None;
        }
        let (_, source_mesh) =
            geometry.cooked_packed_tier(placements, observed.mesh, writer.slot)?;
        let (level, effective_mesh) =
            geometry.cooked_packed_tier(placements, observed.effective_mesh, writer.slot)?;
        let mesh = placements.source().1.meshes.get(writer.slot)?;
        let index_count = mesh.lods.get(level)?.indices;
        if index_count == 0 || index_count as usize != observed.indices.len() {
            return None;
        }
        let mut low = [f32::INFINITY; 3];
        let mut high = [f32::NEG_INFINITY; 3];
        let mut members = Vec::new();
        members.try_reserve_exact(poses.len()).ok()?;
        for &offset in offsets {
            let member = page.member(offset)?;
            if member.entity != certified.entity {
                return None;
            }
            let pose = member.record.pose;
            let affine = crate::transform(pose).compute_affine();
            if member.material != certified.material
                || member.num_members != writer.members
                || member.record.marker.is_some()
                || !(affine.matrix3.determinant() > 0.)
                || poses.get(members.len()) != Some(&affine)
            {
                return None;
            }
            let bounds = caster_instance(mesh.bounds, pose)?.bounds;
            for axis in 0..3 {
                low[axis] = low[axis].min(bounds.low[axis]);
                high[axis] = high[axis].max(bounds.high[axis]);
            }
            members.push((member.ordinal, pose));
        }
        if members.len() != poses.len() {
            return None;
        }
        Some(Self {
            placements: placements.clone(),
            page: Arc::new(SelectedPage {
                id: page_id,
                mesh: writer.slot,
                level,
                index_count,
                members: members.into_boxed_slice(),
                bounds: WorldBounds::new(low.map(f64::from), high.map(f64::from))?,
            }),
            root: page.root(),
            draw_ordinal,
            stock,
            lease: page.lease(),
            source_mesh,
            effective_mesh,
        })
    }

    fn bytes_for(count: usize) -> Option<u64> {
        let fixed = size_of::<Self>() + size_of::<SelectedPage>() + 4 * size_of::<usize>();
        count
            .checked_mul(size_of::<(usize, Pose)>())?
            .checked_add(fixed)?
            .try_into()
            .ok()
    }

    pub fn placements(&self) -> &Arc<PlacementPages> {
        &self.placements
    }

    pub fn page(&self) -> &Arc<SelectedPage> {
        &self.page
    }

    pub fn address(&self) -> (PlacementPageId, Entity, usize) {
        (self.page.id, self.root, self.draw_ordinal)
    }

    pub fn stock(&self) -> &WarmOpaqueShadowDraw {
        &self.stock
    }

    pub fn bytes(&self) -> Option<u64> {
        Self::bytes_for(self.page.members.len())
    }

    /// The entire coverage map for this writer consists of the observed stock entity pair.
    pub fn covered_pair(&self) -> (MainEntity, Entity) {
        let observed = self.stock.observed_draw();
        (observed.entity, observed.render_entity)
    }

    pub fn assets_current(&self) -> bool {
        self.lease.strong_count() > 0
            && self.source_mesh.is_current()
            && self.effective_mesh.is_current()
    }
}

/// The coverage roster and raster source are frozen together before upload.
pub(super) struct SelectedOpaqueCohort {
    pub writers: Vec<SelectedOpaqueWriter>,
    pub pages: Arc<SelectedPages>,
    pub covered: Arc<bevy::pbr::CoveredShadowCasters>,
}

impl SelectedOpaqueCohort {
    pub fn new(writers: Vec<SelectedOpaqueWriter>, limit: u64) -> Option<Self> {
        let placements = writers.first()?.placements();
        let mut covered = bevy::pbr::CoveredShadowCasters::default();
        for writer in &writers {
            let (main, render) = writer.covered_pair();
            if !Arc::ptr_eq(placements, writer.placements())
                || covered.insert(main, render).is_some()
            {
                return None;
            }
        }
        let pages = Arc::new(SelectedPages::new(
            writers.iter().map(|w| w.page().clone()),
        )?);
        let cohort = Self {
            writers,
            pages,
            covered: Arc::new(covered),
        };
        (cohort.bytes()? <= limit).then_some(cohort)
    }

    pub fn placements(&self) -> &Arc<PlacementPages> {
        self.writers[0].placements()
    }
    pub fn assets_current(&self) -> bool {
        self.writers
            .iter()
            .all(SelectedOpaqueWriter::assets_current)
    }
    pub fn bytes(&self) -> Option<u64> {
        self.writers
            .iter()
            .try_fold(size_of::<Self>() as u64, |sum, writer| {
                sum.checked_add(writer.bytes()?)?.checked_add(
                    (size_of::<(MainEntity, Entity)>() + 6 * size_of::<usize>()) as u64,
                )
            })
    }
}
