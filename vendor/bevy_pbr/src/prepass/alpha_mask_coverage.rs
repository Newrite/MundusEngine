use super::*;
use crate::render::{leased_deferred_mask_material, leased_deferred_opaque_material};
use crate::{StandardMaterial, StaticMeshInstanceBuffers};
use bevy_asset::{AssetId, UntypedAssetId};
use bevy_render::render_phase::PhaseItemExtraIndex;
use core::convert::Infallible;
use std::sync::OnceLock;

pub(crate) const MASK_COVERAGE_SHADER_DEF: &str = "MUNDUS_MAIN_LOD_ALPHA_COVERAGE";
const PROBE_SAMPLES_ENV: &str = "MUNDUS_ALPHA_MASK_SAMPLES";
const MAX_CALIBRATION_ITEMS: usize = 16_384;

pub(crate) fn deferred_mask_coverage_requested() -> bool {
    static REQUESTED: OnceLock<bool> = OnceLock::new();
    *REQUESTED.get_or_init(|| std::env::var_os(PROBE_SAMPLES_ENV).is_some())
}

/// The complete prepared phase is an upper bound on commands that actually
/// execute. Unsupported prepared items disqualify cohort equality even if
/// a stock readiness gate later skipped them.
#[doc(hidden)]
pub struct DeferredMaskCoverageCohort {
    pub opaque_items: u64,
    pub verified_opaque_items: u64,
    pub mask_items: u64,
    pub marked_mask_items: u64,
    pub packet_mask_items: u64,
    /// Exact, distinct directly prepared main entity IDs if all masked
    /// phase items can be attributed to one owner each.
    pub mask_main_entities: Option<Vec<u64>>,
}

#[doc(hidden)]
pub fn deferred_mask_coverage_cohort(
    world: &World,
    eye: Entity,
    view: RetainedViewEntity,
    collect_mask_roster: bool,
) -> Option<DeferredMaskCoverageCohort> {
    let inputs = PhaseInputs {
        instances: world.get_resource()?,
        materials: world.get_resource()?,
        pipelines: world.get_resource()?,
        packets: world.get_resource()?,
    };
    let (opaque_items, verified_opaque_items, _) = inputs.scan(
        world,
        view,
        false,
        |item: &Opaque3dDeferred| leased_deferred_opaque_material(world, eye, item),
        |_, _, _| {},
    )?;
    let mut mask_roster = collect_mask_roster.then(Vec::new);
    let (mask_items, marked_mask_items, packet_mask_items) = inputs.scan(
        world,
        view,
        true,
        |item: &AlphaMask3dDeferred| leased_deferred_mask_material(world, eye, item),
        |item, kind, marked| {
            if let Some(roster) = &mut mask_roster {
                if marked
                    && roster.len() < MAX_CALIBRATION_ITEMS
                    && directly_attributable(item, kind)
                {
                    roster.push(item.main_entity().id().to_bits());
                } else {
                    mask_roster = None;
                }
            }
        },
    )?;
    let mask_main_entities = mask_roster.and_then(|mut roster| {
        roster.sort_unstable();
        roster
            .windows(2)
            .all(|pair| pair[0] != pair[1])
            .then_some(roster)
    });
    Some(DeferredMaskCoverageCohort {
        opaque_items,
        verified_opaque_items,
        mask_items,
        marked_mask_items,
        packet_mask_items,
        mask_main_entities,
    })
}

fn directly_attributable(item: &AlphaMask3dDeferred, kind: PreparedBinnedItemKind) -> bool {
    !matches!(
        item.extra_index(),
        PhaseItemExtraIndex::IndirectParametersIndex { .. }
    ) && (kind == PreparedBinnedItemKind::NonMesh
        || item.batch_range().end.checked_sub(item.batch_range().start) == Some(1))
}

struct PhaseInputs<'a> {
    instances: &'a RenderMaterialInstances,
    materials: &'a ErasedRenderAssets<PreparedMaterial>,
    pipelines: &'a PipelineCache,
    packets: &'a StaticMeshInstanceBuffers,
}

impl PhaseInputs<'_> {
    fn scan<P: BinnedPhaseItem + CachedRenderPipelinePhaseItem>(
        &self,
        world: &World,
        view: RetainedViewEntity,
        mask: bool,
        leased_material: impl Fn(&P) -> Option<AssetId<StandardMaterial>>,
        mut observe: impl FnMut(&P, PreparedBinnedItemKind, bool),
    ) -> Option<(u64, u64, u64)> {
        let phase = world
            .get_resource::<ViewBinnedRenderPhases<P>>()?
            .get(&view)?;
        let draw = world
            .get_resource::<DrawFunctions<P>>()?
            .read()
            .get_id::<DrawPrepass>()?;
        let mut visited = 0;
        let mut verified = 0;
        let mut packet_items = 0;
        let complete = phase
            .visit_prepared::<Infallible>(world, |item, kind| {
                visited += 1;
                let nonmesh = kind == PreparedBinnedItemKind::NonMesh;
                let material = if item.draw_function() == draw {
                    (!nonmesh || self.packets.primary_alias(view, item.main_entity()))
                        .then(|| self.instances.mesh_material(item.main_entity()))
                        .flatten()
                } else if nonmesh {
                    leased_material(&item).map(AssetId::untyped)
                } else {
                    None
                };
                let marked = material.is_some_and(|id| self.covers(&item, id, mask));
                if marked {
                    verified += 1;
                    packet_items += u64::from(nonmesh);
                }
                observe(&item, kind, marked);
                Ok(true)
            })
            .unwrap_or_else(|never| match never {});
        complete.then_some((visited, verified, packet_items))
    }

    fn covers(
        &self,
        item: &impl CachedRenderPipelinePhaseItem,
        material_id: UntypedAssetId,
        mask: bool,
    ) -> bool {
        if material_id.type_id() != TypeId::of::<StandardMaterial>() {
            return false;
        }
        let Some(material) = self.materials.get(material_id) else {
            return false;
        };
        if !mask {
            return matches!(
                material.properties.alpha_mode,
                AlphaMode::Opaque | AlphaMode::AlphaToCoverage
            );
        }
        if !matches!(material.properties.alpha_mode, AlphaMode::Mask(_)) {
            return false;
        }
        let pipeline = item.cached_pipeline();
        self.pipelines.get_render_pipeline(pipeline).is_some()
            && self.pipelines.get_render_pipeline_descriptor(pipeline)
                .fragment.as_ref()
                .is_some_and(|fragment| {
                    fragment.shader_defs.iter().any(|def| {
                        matches!(def, ShaderDefVal::Bool(name, true) if name.as_ref() == MASK_COVERAGE_SHADER_DEF)
                    })
                })
    }
}
