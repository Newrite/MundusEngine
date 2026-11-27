//! Opt-in evidence for the held startup color view.
use super::*;
use bevy_material::RenderPhaseType;

/// The main-color static scene's active indirect and direct runs are ready.
#[derive(Debug, Hash, PartialEq, Eq, Clone, SystemSet)]
pub struct PrepareStaticColorGpuScene;

/// The requested color choice and whether it meets the authored detail goal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct StaticColorRequirement {
    /// The persistent static model owner in the main world.
    pub owner: Entity,
    /// The view's alternate, when it differs from stock.
    pub selection: Option<StaticColorLod>,
    /// Whether the current selected tier satisfies the authored detail goal.
    pub detail_ready: bool,
}

/// Prepared colors, invisible or replaced owners, and outstanding visible detail.
#[derive(Clone, Copy, Default)]
pub struct StaticColorCoverage {
    /// Visible choices present in an active G-buffer run.
    pub prepared: usize,
    /// Choices culled by the eye or replaced by the forest partition.
    pub outside_scope: usize,
    /// Choices inside the current scope with finer authored detail pending.
    pub detail_pending: usize,
}

impl StaticColorCoverage {
    /// Number of choices ready for this eye.
    pub fn confirmed(self) -> usize {
        self.prepared + self.outside_scope
    }
}

/// Attest the choices backed by the actual prepared draw. Authored detail
/// applies to the held eye and its current forest partition.
pub fn static_color_lods_confirmed(
    world: &World,
    eye: Entity,
    expected: &[StaticColorRequirement],
) -> StaticColorCoverage {
    let Some(sources) = DrawSources::new(world) else {
        return StaticColorCoverage::default();
    };
    let Some(view) = world
        .get_resource::<StaticGpuScene>()
        .and_then(|scene| scene.views.get(&eye))
        .filter(|view| view.active)
    else {
        return StaticColorCoverage::default();
    };
    if view_bindings(world, eye).is_none() {
        return StaticColorCoverage::default();
    }

    let frustum = world.get::<Frustum>(eye);
    let mut coverage = StaticColorCoverage::default();
    for wanted in expected {
        let entity = MainEntity::from(wanted.owner);
        if sources.models.primary_claims(eye, entity)
            || frustum.is_some_and(|frustum| {
                sources
                    .models
                    .gpu_frustum_bounds(entity)
                    .is_some_and(|(bounds, transform)| {
                        !frustum.intersects_obb(bounds, transform, true, false)
                    })
            })
        {
            coverage.outside_scope += 1;
        } else if !wanted.detail_ready {
            coverage.detail_pending += 1;
        } else if let Some(lod) = wanted.selection
            && view
                .phases
                .iter()
                .any(|phase| prepared_color(phase, &sources, entity, lod).is_some())
        {
            coverage.prepared += 1;
        }
    }
    coverage
}

fn prepared_color(
    scene: &PhaseScene,
    sources: &DrawSources<'_>,
    entity: MainEntity,
    lod: StaticColorLod,
) -> Option<()> {
    let member = scene.members.get(&entity)?;
    if member.queued.source != lod.source || member.target_material != Some(lod.material) {
        return None;
    }
    let slot = member.slot?;
    let key = slot.run;
    let run = scene.runs.get(&key)?;
    if !(run.active || run.direct_ready) || !run.members.contains(&entity) {
        return None;
    }
    let job = run.jobs.get(slot.index as usize)?;
    let material = sources.materials.get(lod.material.untyped())?;
    let phase = match material.properties.render_phase_type {
        RenderPhaseType::Opaque => Opaque3dDeferred::INDEX,
        RenderPhaseType::AlphaMask => AlphaMask3dDeferred::INDEX,
        _ => return None,
    };
    let geometry = IndexedGeometry::new(
        &ShadowDrawGeometry::get(lod.mesh, sources.meshes, sources.allocator)?,
        sources.allocator,
    )?;
    let metadata = geometry.decode(sources.allocator)?;
    let index_width = if geometry.format == IndexFormat::Uint16 {
        2
    } else {
        4
    };
    (key.phase == phase
        && key.material == material.binding.group.0
        && job.bindings[0] == u32::from(material.binding.slot.0)
        && key.vertex == geometry.vertex
        && key.index == geometry.index
        && key.index_width == index_width
        && job.first_index == geometry.job.first_index
        && job.index_count == geometry.job.index_count
        && job.base_vertex == geometry.job.base_vertex
        && key.metadata == metadata.map(|(slab, _)| slab)
        && job.bindings[1] == metadata.map_or(u32::MAX, |(_, index)| index))
    .then_some(())
}
