//! Prepared compact geometry for model-owned point and spot shadow groups.

use super::*;
use crate::render::stock_local_depth::LayerInputs;
use alloc::sync::Weak;
use bevy_ecs::system::SystemParam;
use bevy_render::{render_phase::BinnedRenderPhase, view::RenderShadowMapVisibleEntities};
use core::ops::Range;

/// A live compact selection. The buffer and render pipeline IDs identify their physical incarnations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadyCompactShadow {
    pub key: CompactShadowKey,
    pub certificate: CompactShadowCertificate,
    pub cached: CachedRenderPipelineId,
    pub pipeline: RenderPipelineId,
    pub buffer: BufferId,
}

/// Physical indexed geometry available to a prepared local group. Material texels,
/// model rows and light state have separate owners and revisions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalShadowGeometry {
    Full {
        mesh: AssetId<Mesh>,
        upload: Option<u64>,
        pipeline: RenderPipelineId,
        vertex_buffer: BufferId,
        vertices: Range<u32>,
        vertex_stride: u64,
        index_buffer: BufferId,
        indices: Range<u32>,
        index_format: IndexFormat,
    },
    Compact(ReadyCompactShadow),
}

impl LocalShadowGeometry {
    fn full(
        geometry: &ShadowDrawGeometry,
        pipeline: RenderPipelineId,
        allocator: &MeshAllocator,
    ) -> Option<Self> {
        let indexed = geometry.prepared_indexed()?;
        Some(Self::Full {
            mesh: geometry.id,
            upload: allocator.mesh_content_generation(geometry.id),
            pipeline,
            vertex_buffer: indexed.vertex.buffer.id(),
            vertices: indexed.vertex.range.clone(),
            vertex_stride: indexed.mesh.layout.0.layout().array_stride,
            index_buffer: indexed.index_buffer,
            indices: indexed.indices,
            index_format: indexed.index_format,
        })
    }
}

/// The current group's desired product and ready geometry can differ while an alternate prepares.
#[derive(Clone)]
pub struct PreparedLocalShadowGeometry {
    pub source: OpaqueShadowSource,
    pub desired: Option<CompactShadowKey>,
    pub effective: LocalShadowGeometry,
    pub model_generation: Weak<()>,
    fallback: AssetId<Mesh>,
    batch: ShadowBatchSetKey,
}

impl PreparedLocalShadowGeometry {
    pub(crate) fn triangles(&self) -> u64 {
        let indices = match &self.effective {
            LocalShadowGeometry::Full { indices, .. } => indices.end - indices.start,
            LocalShadowGeometry::Compact(ready) => ready.certificate.indices,
        };
        u64::from(indices / 3) * u64::from(self.source.members)
    }

    pub(crate) fn same_depth(&self, other: &Self) -> bool {
        self.source == other.source
            && self.batch == other.batch
            && self.effective == other.effective
            && self.model_generation.ptr_eq(&other.model_generation)
    }

    /// The group can keep the same source handles while replacing its model rows.
    pub fn matches_model(&self, source: OpaqueShadowSource, generation: &Arc<()>) -> bool {
        self.source == source && self.model_generation.as_ptr() == Arc::as_ptr(generation)
    }
}

#[derive(Default)]
pub(super) struct LocalGeometry {
    frame: Option<u32>,
    groups: HashMap<(Entity, MainEntity), PreparedLocalShadowGeometry>,
    pub(super) demand: HashSet<CompactShadowKey>,
    layers: EntityHashMap<LayerInputs>,
}

impl LocalGeometry {
    fn begin(&mut self, frame: u32) {
        self.layers
            .retain(|_, layer| Some(layer.frame) == self.frame);
        self.frame = Some(frame);
        self.groups.clear();
        self.demand.clear();
    }

    fn insert(&mut self, view: Entity, main: MainEntity, choice: PreparedLocalShadowGeometry) {
        if let Some(desired) = choice.desired {
            self.demand.insert(desired);
        }
        if let LocalShadowGeometry::Compact(ready) = choice.effective {
            self.demand.insert(ready.key);
        }
        self.groups.insert((view, main), choice);
    }
}

impl CompactShadowGeometry {
    pub(crate) fn local_layer(&self, frame: u32, view: Entity) -> Option<&LayerInputs> {
        self.local
            .layers
            .get(&view)
            .filter(|layer| layer.frame == frame && layer.complete())
    }

    pub(crate) fn mixed_layer(&self, frame: u32, view: Entity) -> Option<&LayerInputs> {
        self.local
            .layers
            .get(&view)
            .filter(|layer| layer.frame == frame && layer.mixed())
    }

    /// Geometry choices are available only for the current publication of this physical phase.
    pub fn prepared_local(
        &self,
        frame: u32,
        view: Entity,
        entity: MainEntity,
    ) -> Option<&PreparedLocalShadowGeometry> {
        if self.local.frame != Some(frame) {
            return None;
        }
        let choice = self.local.groups.get(&(view, entity))?;
        if let LocalShadowGeometry::Compact(ready) = choice.effective {
            self.ready_allocation(ready)?;
        }
        Some(choice)
    }

    /// Demand from current physical local groups, independent of observed raster submissions.
    pub fn local_demand(&self) -> impl Iterator<Item = CompactShadowKey> + '_ {
        self.local.demand.iter().copied()
    }

    pub(in crate::render::mesh) fn local_choice(
        &self,
        frame: u32,
        view: Entity,
        item: &Shadow,
        groups: &StaticMeshInstanceBuffers,
    ) -> Option<&PreparedLocalShadowGeometry> {
        let main = item.main_entity();
        if self.local.frame != Some(frame) {
            return None;
        }
        let choice = self.local.groups.get(&(view, main))?;
        if choice.batch != item.batch_set_key
            || item.bin_key.asset_id != choice.source.mesh.untyped()
            || !choice.matches_model(groups.depth_source(main)?, &groups.depth_generation(main)?)
        {
            return None;
        }
        Some(choice)
    }

    pub(in crate::render::mesh) fn bind_local<'a>(
        &'a self,
        view: Entity,
        choice: &PreparedLocalShadowGeometry,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
        pipelines: &'a PipelineCache,
        cards: Option<&PairedShadowCards>,
    ) -> Option<ShadowDrawGeometry<'a>> {
        if cards.is_some_and(|owner| owner.owns(view, choice.fallback)) {
            return None;
        }
        let mut geometry = ShadowDrawGeometry::get(choice.fallback, meshes, allocator)?;
        match choice.effective {
            LocalShadowGeometry::Compact(ready) => {
                geometry.compact =
                    Some(self.bind(view, choice.batch.pipeline, ready, pipelines)?);
            }
            LocalShadowGeometry::Full { .. } => {
                let pipeline = pipelines.get_render_pipeline(choice.batch.pipeline)?;
                if LocalShadowGeometry::full(&geometry, pipeline.id(), allocator)?
                    != choice.effective
                {
                    return None;
                }
            }
        }
        Some(geometry)
    }
}

/// Called inside the owner's existing physical local-phase membership traversal, after model
/// and compact resource publication. No raster pass needs to run to maintain this demand.
#[derive(SystemParam)]
pub struct PrepareLocalShadowGeometry<'w, 's> {
    owner: Option<ResMut<'w, CompactShadowGeometry>>,
    visibility: Query<'w, 's, &'static RenderShadowMapVisibleEntities>,
    prepass: Res<'w, crate::PrepassPipeline>,
    mixed_seeds: Option<Res<'w, crate::MixedLocalShadowSeeds>>,
    group_commands: Res<'w, crate::LocalShadowGroupCommands>,
    instances: Res<'w, RenderMeshInstances>,
    materials: Res<'w, RenderMaterialInstances>,
    prepared: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    pipelines: Res<'w, PipelineCache>,
    cards: Option<Res<'w, PairedShadowCards>>,
}

impl PrepareLocalShadowGeometry<'_, '_> {
    pub fn begin(&mut self, frame: u32) {
        if let Some(owner) = self.owner.as_deref_mut() {
            owner.local.begin(frame);
        }
    }

    pub fn generated_preference(
        &self,
        mesh: AssetId<Mesh>,
        error_limit: f64,
    ) -> Option<CompactShadowTier> {
        self.owner
            .as_deref()?
            .generated_preference(mesh, error_limit)
    }

    /// Opens the complete physical phase. The selector supplies every NonMesh bin in its normal walk.
    pub fn begin_layer(
        &mut self,
        frame: u32,
        view: Entity,
        light: Entity,
        retained: RetainedViewEntity,
        phase: &BinnedRenderPhase<Shadow>,
    ) {
        let Some(owner) = self.owner.as_deref_mut() else {
            return;
        };
        let expected = self
            .visibility
            .get(light)
            .ok()
            .and_then(|maps| maps.subviews.get(&retained))
            .filter(|_| {
                phase.multidrawable_meshes.is_empty()
                    && phase.batchable_meshes.is_empty()
                    && phase.unbatchable_meshes.is_empty()
            })
            .and_then(|(_, visible)| match visible.get::<Mesh3d>() {
                None => Some(0),
                Some(meshes) if meshes.entities_gpu_culling.is_empty() => {
                    Some(meshes.entities_cpu_culling.len())
                }
                Some(_) => None,
            });
        let layer = owner.local.layers.entry(view).or_default();
        layer.begin(frame, expected);
        if self.mixed_seeds.is_some() && !phase.non_mesh_items.is_empty() {
            let mut residual = phase
                .multidrawable_meshes
                .keys()
                .chain(phase.batchable_meshes.keys().map(|(batch, _)| batch))
                .chain(phase.unbatchable_meshes.keys().map(|(batch, _)| batch))
                .peekable();
            if residual.peek().is_some()
                && residual.all(|batch| {
                    self.group_commands.direct(batch.draw_function).is_some()
                        && self.pipelines.get_render_pipeline(batch.pipeline).is_some()
                        && crate::render::shadow_tile_overlay::stock_rigid_depth_pipeline(
                            self.pipelines
                                .get_render_pipeline_descriptor(batch.pipeline),
                            self.prepass.default_prepass_shader.id(),
                        )
                })
            {
                layer.allow_mixed();
            }
        }
    }

    /// A custom phase command denies certification, including one outside mesh visibility.
    pub fn reject_layer(&mut self, view: Entity) {
        if let Some(layer) = self
            .owner
            .as_deref_mut()
            .and_then(|owner| owner.local.layers.get_mut(&view))
        {
            layer.reject();
        }
    }

    pub fn finish_layer(&mut self, view: Entity) {
        if let Some(layer) = self
            .owner
            .as_deref_mut()
            .and_then(|owner| owner.local.layers.get_mut(&view))
        {
            layer.finish();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &mut self,
        view: Entity,
        main: MainEntity,
        render: Entity,
        light: Entity,
        retained: RetainedViewEntity,
        batch: &ShadowBatchSetKey,
        bin: &ShadowBinKey,
        preferred: Option<CompactShadowTier>,
        choices: &StaticMeshShadowLods,
        groups: &StaticMeshInstanceBuffers,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) {
        let Some(owner) = self.owner.as_deref_mut() else {
            return;
        };
        if let Some(layer) = owner.local.layers.get_mut(&view) {
            layer.visit();
            if owner.local.groups.contains_key(&(view, main)) {
                layer.reject();
            }
        }
        let Some(source) = groups.depth_source(main) else {
            return;
        };
        if bin.asset_id != source.mesh.untyped()
            || self.instances.mesh_asset_id(main) != Some(source.mesh)
            || self.materials.mesh_material(main) != Some(source.material.untyped())
        {
            return;
        }
        let Some(material) = self.prepared.get(source.material.untyped()) else {
            return;
        };
        if batch
            .material_bind_group_index
            .is_some_and(|slot| slot != material.binding.group.0)
        {
            return;
        }
        let Some(stock) = self.pipelines.get_render_pipeline(batch.pipeline) else {
            return;
        };
        let Some(geometry) = choices
            .replacement(view, source.mesh, &self.materials, main, meshes, allocator)
            .or_else(|| ShadowDrawGeometry::get(source.mesh, meshes, allocator))
        else {
            return;
        };
        if self
            .cards
            .as_deref()
            .is_some_and(|cards| cards.owns(view, geometry.id))
        {
            return;
        }
        let Some(full) = LocalShadowGeometry::full(&geometry, stock.id(), allocator) else {
            return;
        };
        let Some(generation) = groups.depth_generation(main) else {
            return;
        };
        let mut desired = None;
        let ready = owner.resolve(
            view,
            geometry.id,
            preferred.map(|tier| (source.mesh, tier)),
            geometry.mesh,
            batch,
            material,
            &self.pipelines,
            |key| {
                desired.get_or_insert(key);
            },
        );
        let effective = ready.map_or(full, |(signature, _)| {
            LocalShadowGeometry::Compact(signature)
        });
        let choice = PreparedLocalShadowGeometry {
            source,
            desired,
            effective,
            model_generation: Arc::downgrade(&generation),
            fallback: geometry.id,
            batch: batch.clone(),
        };
        if let Some(layer) = owner.local.layers.get_mut(&view) {
            let visible = self
                .visibility
                .get(light)
                .ok()
                .and_then(|v| v.subviews.get(&retained))
                .and_then(|(_, visible)| visible.get::<Mesh3d>());
            let descriptor = self
                .pipelines
                .get_render_pipeline_descriptor(batch.pipeline);
            if matches!(material.properties.alpha_mode, AlphaMode::Opaque)
                && !matches!(
                    choice.effective,
                    LocalShadowGeometry::Full { upload: None, .. }
                )
                && groups.partition_draws(main).is_none()
                && compatible_static_layout(geometry.mesh, geometry.mesh)
                && crate::render::shadow_tile_overlay::stock_rigid_depth_pipeline(
                    descriptor,
                    self.prepass.default_prepass_shader.id(),
                )
                && visible.is_some_and(|visible| visible.entity_pair_is_visible(render, main))
            {
                layer.member(main, &choice);
            } else {
                layer.reject();
            }
        }
        owner.local.insert(view, main, choice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_render::render_phase::DrawFunctionId;

    fn group(
        source: OpaqueShadowSource,
        key: CompactShadowKey,
        token: &Arc<()>,
    ) -> PreparedLocalShadowGeometry {
        PreparedLocalShadowGeometry {
            source,
            model_generation: Arc::downgrade(token),
            fallback: source.mesh,
            desired: Some(key),
            batch: ShadowBatchSetKey {
                pipeline: CachedRenderPipelineId::INVALID,
                draw_function: DrawFunctionId(0),
                material_bind_group_index: None,
                slabs: default(),
            },
            effective: LocalShadowGeometry::Full {
                mesh: source.mesh,
                upload: Some(1),
                pipeline: RenderPipelineId::new(),
                vertex_buffer: BufferId::new(),
                vertices: 0..5,
                vertex_stride: 32,
                index_buffer: BufferId::new(),
                indices: 2..14,
                index_format: IndexFormat::Uint32,
            },
        }
    }

    #[test]
    fn prepared_local_demand_survives_skipped_raster_and_withdraws_missing_phase_members() {
        let mut world = World::new();
        let view = world.spawn_empty().id();
        let main = MainEntity::from(world.spawn_empty().id());
        let source = OpaqueShadowSource {
            mesh: AssetId::default(),
            material: AssetId::default(),
            members: 3,
        };
        let key = CompactShadowKey {
            mesh: source.mesh,
            layout: CompactShadowLayout::PositionUv,
            tier: CompactShadowTier::Authored(2),
        };
        let token = Arc::new(());
        let mut owner = CompactShadowGeometry::new(DedicatedGpuBudget::new(|_| None, || 0));
        for frame in 17..19 {
            owner.local.begin(frame);
            owner.local.insert(view, main, group(source, key, &token));
            assert_eq!(owner.stats(key.layout).draws, 0);
            assert_eq!(owner.local_demand().collect::<Vec<_>>(), [key]);
            assert_eq!(owner.demanded().collect::<Vec<_>>(), [key]);
            let choice = owner.prepared_local(frame, view, main).unwrap();
            assert_eq!(choice.desired, Some(key));
            assert!(matches!(choice.effective, LocalShadowGeometry::Full { .. }));
            assert!(choice.matches_model(source, &token));
            assert!(!choice.matches_model(source, &Arc::new(())));
            assert!(owner.prepared_local(frame - 1, view, main).is_none());
        }
        owner.local.begin(19);
        assert!(owner.local_demand().next().is_none());
        assert!(owner.prepared_local(19, view, main).is_none());
    }

    #[test]
    fn stock_local_depth_uses_effective_geometry_model_and_material_identity() {
        let source = OpaqueShadowSource {
            mesh: AssetId::default(),
            material: AssetId::default(),
            members: 2,
        };
        let key = CompactShadowKey {
            mesh: source.mesh,
            layout: CompactShadowLayout::Position,
            tier: CompactShadowTier::Exact,
        };
        let token = Arc::new(());
        let old = group(source, key, &token);
        let mut current = old.clone();
        current.desired = None;
        assert!(
            old.same_depth(&current),
            "pending preference does not change physical depth"
        );
        let token2 = Arc::new(());
        current.model_generation = Arc::downgrade(&token2);
        assert!(!old.same_depth(&current));
        current = old.clone();
        if let LocalShadowGeometry::Full { pipeline, .. } = &mut current.effective {
            *pipeline = RenderPipelineId::new();
        }
        assert!(
            !old.same_depth(&current),
            "compiled shader incarnation changed"
        );
        current = old.clone();
        current.source.members += 1;
        assert!(!old.same_depth(&current));
        current = old.clone();
        if let LocalShadowGeometry::Full { upload, .. } = &mut current.effective {
            *upload = Some(2);
        }
        assert!(
            !old.same_depth(&current),
            "same physical address, different mesh bytes"
        );
    }

    #[test]
    fn withdrawn_compact_incarnation_cannot_certify_effective_geometry() {
        let mut world = World::new();
        let view = world.spawn_empty().id();
        let main = MainEntity::from(world.spawn_empty().id());
        let source = OpaqueShadowSource {
            mesh: AssetId::default(),
            material: AssetId::default(),
            members: 1,
        };
        let key = CompactShadowKey {
            mesh: source.mesh,
            layout: CompactShadowLayout::Position,
            tier: CompactShadowTier::Authored(1),
        };
        let token = Arc::new(());
        let mut choice = group(source, key, &token);
        choice.effective = LocalShadowGeometry::Compact(ReadyCompactShadow {
            key,
            certificate: CompactShadowCertificate {
                generation: 2,
                product: [3; 32],
                tier: CompactShadowProductTier::Authored(1),
                vertices: 3,
                indices: 3,
            },
            cached: CachedRenderPipelineId::INVALID,
            pipeline: RenderPipelineId::new(),
            buffer: BufferId::new(),
        });
        let mut owner = CompactShadowGeometry::new(DedicatedGpuBudget::new(|_| None, || 0));
        owner.local.begin(2);
        owner.local.insert(view, main, choice);
        assert!(owner.prepared_local(2, view, main).is_none());
        assert_eq!(owner.local_demand().collect::<Vec<_>>(), [key]);
    }
}
