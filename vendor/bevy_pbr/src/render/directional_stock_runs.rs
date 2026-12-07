//! Record current rigid stock casters as contiguous indexed instance spans.
//! The prepared bin defines membership. A missing source leaves a real hole.
use super::*;
use crate::render::mesh::{RigidShadowDraw, ShadowCasterMaterial};
use bevy_platform::collections::HashMap;
use bevy_render::render_resource::RenderPipeline;
use core::hash::Hash;

#[path = "directional_scene.rs"]
mod directional_scene;
pub(crate) use directional_scene::{DirectionalScene, prepare as prepare_directional_scene};
pub use directional_scene::{
    DirectionalPackedDrawProbe, DirectionalPackedDrawReceipt, DirectionalPackedRunReceipt,
    DirectionalPackedSubmission,
};

struct Run<C> {
    command: C,
    rows: Range<u32>,
    sources: u32,
}

// Bins enumerate entity pairs, not GPU row addresses. Link both ends so an
// out-of-order middle member can join two spans without sorting the view.
struct Runs<P, C> {
    starts: HashMap<(P, u32), usize>,
    ends: HashMap<(P, u32), usize>,
    runs: Vec<Option<Run<C>>>,
}

impl<P: Copy + Eq + Hash, C> Runs<P, C> {
    fn new() -> Self {
        Self {
            starts: HashMap::default(),
            ends: HashMap::default(),
            runs: Vec::new(),
        }
    }

    fn push(&mut self, page: P, rows: Range<u32>, command: C, same: impl Fn(&C, &C) -> bool) {
        let compatible = |slot: &&usize| {
            self.runs[**slot]
                .as_ref()
                .is_some_and(|run| same(&command, &run.command))
        };
        let left = self
            .ends
            .get(&(page, rows.start))
            .filter(compatible)
            .copied();
        let right = self
            .starts
            .get(&(page, rows.end))
            .filter(compatible)
            .copied();
        if left.is_some() {
            self.ends.remove(&(page, rows.start));
        }
        if right.is_some() {
            self.starts.remove(&(page, rows.end));
        }
        match (left, right) {
            (Some(left), Some(right)) => {
                let tail = self.runs[right].take().unwrap();
                let head = self.runs[left].as_mut().unwrap();
                head.rows.end = tail.rows.end;
                head.sources += 1 + tail.sources;
                self.ends.insert((page, head.rows.end), left);
            }
            (Some(left), None) => {
                let head = self.runs[left].as_mut().unwrap();
                head.rows.end = rows.end;
                head.sources += 1;
                self.ends.insert((page, rows.end), left);
            }
            (None, Some(right)) => {
                let tail = self.runs[right].as_mut().unwrap();
                tail.rows.start = rows.start;
                tail.sources += 1;
                self.starts.insert((page, rows.start), right);
            }
            (None, None) => {
                let slot = self.runs.len();
                self.starts.insert((page, rows.start), slot);
                self.ends.insert((page, rows.end), slot);
                self.runs.push(Some(Run {
                    command,
                    rows,
                    sources: 1,
                }));
            }
        }
    }

    fn drain(&mut self) -> impl Iterator<Item = Run<C>> + '_ {
        self.starts.clear();
        self.ends.clear();
        self.runs.drain(..).flatten()
    }
}

struct Command<'w> {
    cached: CachedRenderPipelineId,
    pipeline: &'w RenderPipeline,
    model: &'w BindGroup,
    material: &'w BindGroup,
    geometry: RigidShadowDraw<'w>,
    source: AssetId<Mesh>,
}

impl Command<'_> {
    // Pipeline/command/bin are constant until the next flush. The model group
    // is the endpoint key. The actual material group can differ within a bin.
    fn same(&self, other: &Self) -> bool {
        self.material.id() == other.material.id()
            && self.geometry.same(&other.geometry)
    }
}

impl<'w> RigidShadowReplay<'w> {
    fn stock_command(
        &self,
        draws: &OpaqueDraws<'w>,
        item: &Shadow,
        pipeline: &'w RenderPipeline,
    ) -> Option<(Command<'w>, Range<u32>)> {
        self.stock_command_with_demand(draws, item, pipeline, |key| {
            if let Some(compact) = draws.compact {
                compact.demand_directional([key]);
            }
        })
    }

    fn stock_command_with_demand(
        &self,
        draws: &OpaqueDraws<'w>,
        item: &Shadow,
        pipeline: &'w RenderPipeline,
        demand: impl FnMut(crate::CompactShadowKey),
    ) -> Option<(Command<'w>, Range<u32>)> {
        let entity = item.main_entity();
        let mesh = draws.instances?.mesh_asset_id(entity)?;
        if item.bin_key.asset_id != mesh.untyped()
            || !matches!(item.extra_index, PhaseItemExtraIndex::None)
            || item.batch_range.len() != 1
        {
            return None;
        }
        let models = draws.models?;
        let (model, rows, material_id, slot) = models.stock_rigid_rows(entity, mesh)?;
        let materials = draws.materials?;
        let prepared = draws.prepared_materials?;
        if materials.mesh_material(entity)? != material_id.untyped() {
            return None;
        }
        let material = prepared.get(material_id.untyped())?;
        let key = &item.batch_set_key;
        let reads_material = key.draw_function == draws.stock.material;
        if material.binding.slot != slot
            || key.material_bind_group_index != reads_material.then_some(material.binding.group.0)
            || !matches!(
                material.properties.alpha_mode,
                AlphaMode::Opaque | AlphaMode::Mask(_)
            )
            || (!reads_material && !matches!(material.properties.alpha_mode, AlphaMode::Opaque))
        {
            return None;
        }
        let binding = if reads_material {
            draws
                .standard_materials?
                .get(material.binding.group)?
                .bind_group()?
        } else {
            self.empty_group
        };
        let meshes = draws.meshes?;
        let allocator = draws.allocator?;
        let geometry = DrawShadowMesh::select_geometry_with_demand(
            item,
            draws.view,
            mesh,
            true,
            draws.lods,
            draws.cards,
            draws.compact,
            Some(models),
            Some(ShadowCasterMaterial {
                id: material_id.untyped(),
                prepared: Some(material),
            }),
            meshes,
            allocator,
            draws.pipelines?,
            demand,
        )
        .or_else(|| ShadowDrawGeometry::get(mesh, meshes, allocator))?;
        let geometry = geometry.into_rigid_draw()?;
        Some((
            Command {
                cached: key.pipeline,
                pipeline,
                model,
                material: binding,
                geometry,
                source: mesh,
            },
            rows,
        ))
    }
}

#[derive(Default)]
struct Issued {
    sources: u64,
    commands: u64,
    merged: u64,
    index_references: u64,
    #[cfg(feature = "render-debug")]
    members: Vec<bevy_render::render_phase::SubmittedMesh>,
}

impl Issued {
    fn flush<'w>(
        &mut self,
        runs: &mut Runs<BindGroupId, Command<'w>>,
        bindings: &RigidShadowReplay<'w>,
        pass: &mut TrackedRenderPass<'w>,
    ) {
        for Run {
            command,
            rows,
            sources,
        } in runs.drain()
        {
            let references = u64::from(command.geometry.index_count()) * (rows.end - rows.start) as u64;
            bindings.bind(
                pass,
                command.cached,
                command.pipeline,
                command.model,
                command.material,
            );
            command.geometry.record(pass, rows);
            self.sources += u64::from(sources);
            self.commands += 1;
            self.merged += u64::from(sources > 1);
            self.index_references += references;
        }
        #[cfg(feature = "render-debug")]
        if let Some(receipt) = pass.submitted_geometry() {
            receipt.draws.append(&mut self.members);
        }
    }
}

/// Called only by the ordinary, unobserved, non-seeded early directional pass.
/// Returning None leaves every prepared item to its registered draw function.
pub(crate) fn render_directional_stock_runs<'w>(
    world: &'w World,
    view: Entity,
    phase: &BinnedRenderPhase<Shadow>,
    pass: &mut TrackedRenderPass<'w>,
) -> Option<Result<(), DrawError>> {
    let LightEntity::Directional { cascade_index, .. } = world.get::<LightEntity>(view)? else {
        return None;
    };
    if world.get::<NoIndirectDrawing>(view).is_none()
        || world.get::<OcclusionCulling>(view).is_some()
    {
        return None;
    }
    let draws = OpaqueDraws::for_stock_phase(world, view)?;
    let bindings = RigidShadowReplay::new(world, view)?;
    if !draws.preprocessing_ready {
        return None;
    }
    let pipelines = draws.pipelines?;
    let observing = tracing::enabled!(tracing::Level::DEBUG);
    let owns_census = observing && pass.draw_census().is_none();
    if owns_census {
        pass.start_draw_census();
    }
    let started = observing.then(std::time::Instant::now);
    let mut runs = Runs::new();
    let mut bin = None;
    let mut pipeline = None;
    let mut issued = Issued::default();
    let mut fallbacks = 0_u64;
    let indirect = directional_scene::record(world, view, phase, pass, &bindings);
    let mut replace = |pass: &mut TrackedRenderPass<'w>, item: &Shadow, kind| {
        if bin
            .as_ref()
            .is_none_or(|(batch, bin)| (batch, bin) != (&item.batch_set_key, &item.bin_key))
        {
            issued.flush(&mut runs, &bindings, pass);
            let key = &item.batch_set_key;
            pipeline = (key.draw_function == draws.stock.material
                || key.draw_function == draws.stock.depth_only)
                .then(|| pipelines.get_render_pipeline(key.pipeline))
                .flatten();
            bin = Some((key.clone(), item.bin_key.clone()));
        }
        if kind == PreparedBinnedItemKind::Unbatchable
            && let Some((command, rows)) =
                pipeline.and_then(|pipeline| bindings.stock_command(&draws, item, pipeline))
        {
            if let Some(receipt) = command.geometry.independent_caster(
                item.main_entity(), command.source, rows.end - rows.start,
            ) {
                pass.record_mesh_draw(receipt);
            }
            #[cfg(feature = "render-debug")]
            if pass.submitted_geometry().is_some() {
                let (owner, lod) = command.geometry.capture_tier();
                let group_bounds = (owner == "compact_authored").then(|| {
                    draws.models?.diagnostic_authored_group_bounds(item.main_entity(), command.source, command.model, &rows)
                }).flatten();
                issued.members.push(bevy_render::render_phase::SubmittedMesh {
                    entity: item.main_entity(), source: command.source,
                    ownership: bevy_render::render_phase::GeometryOwnership::StaticModel,
                    emitted: command.geometry.mesh_id(), owner,
                    rows: rows.clone(), index_count: command.geometry.index_count(), vertex_count: 0,
                    generation: None, lod,
                    group_bounds,
                    rigid_bounds_issue: None,
                });
            }
            runs.push(command.model.id(), rows, command, Command::same);
            ControlFlow::Continue(false)
        } else {
            issued.flush(&mut runs, &bindings, pass);
            fallbacks += 1;
            ControlFlow::Continue(true)
        }
    };
    let result = match indirect {
        Some(Ok(())) => phase.render_stock_with_replacements(pass, world, view, &mut replace),
        Some(Err(err)) => Err(err),
        None => phase.render_with_replacements(pass, world, view, &mut replace),
    };
    // An error can occur only in an original tuple, after the preceding run flushed.
    if result.is_ok() {
        issued.flush(&mut runs, &bindings, pass);
    }
    if let (Some(started), Some(census)) = (started, pass.draw_census()) {
        tracing::debug!(
            frame = world.resource::<FrameCount>().0,
            cascade = *cascade_index,
            ?view,
            resolved_source_draws = issued.sources,
            issued_run_draws = issued.commands,
            issued_merged_draws = issued.merged,
            saved_draws = issued.sources - issued.commands,
            index_references = issued.index_references,
            fallback_items = fallbacks,
            physical_draws = census.draws,
            pipeline_sets = census.pipeline_sets,
            direct_draws = census.direct_draws,
            raw_pass_accesses = census.raw_accesses,
            direct_index_references = census.direct_index_references,
            direct_vertex_references = census.direct_vertex_references,
            encode_us = started.elapsed().as_micros() as u64,
            complete = result.is_ok(),
            "directional stock run commands"
        );
    }
    if owns_census {
        pass.end_draw_census();
    }
    Some(result.map(|_| ()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_both_ends_only_for_the_same_binding_and_geometry() {
        let mut runs = Runs::new();
        for (page, rows, geometry) in [
            (1, 0..2, 'a'),
            (1, 5..9, 'a'),
            (1, 2..5, 'a'),
            (1, 9..12, 'b'),
            (2, 12..16, 'b'),
            (1, 14..17, 'b'),
        ] {
            runs.push(page, rows, geometry, PartialEq::eq);
        }
        let commands: Vec<_> = runs
            .drain()
            .map(|run| (run.command, run.rows, run.sources))
            .collect();
        assert_eq!(
            commands,
            [
                ('a', 0..9, 3),
                ('b', 9..12, 1),
                ('b', 12..16, 1),
                ('b', 14..17, 1)
            ]
        );
    }

    #[test]
    fn a_barrier_or_missing_row_cannot_be_crossed() {
        let mut runs = Runs::new();
        runs.push(1, 0..4, 7, PartialEq::eq);
        assert_eq!(runs.drain().count(), 1);
        runs.push(1, 4..7, 7, PartialEq::eq);
        runs.push(1, 8..11, 7, PartialEq::eq);
        let issued: Vec<_> = runs.drain().map(|run| run.rows).collect();
        assert_eq!(issued, [4..7, 8..11]);
    }
}
