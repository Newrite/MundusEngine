//! Prepared compact geometry for model-owned point and spot shadow groups.

use super::*;
use alloc::sync::Weak;
use bevy_ecs::system::SystemParam;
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
    fn full(geometry: &ShadowDrawGeometry, pipeline: RenderPipelineId) -> Option<Self> {
        let indexed = geometry.prepared_indexed()?;
        Some(Self::Full {
            mesh: geometry.id,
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
}

impl LocalGeometry {
    fn begin(&mut self, frame: u32) {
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
                if LocalShadowGeometry::full(&geometry, pipeline.id())? != choice.effective {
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
pub struct PrepareLocalShadowGeometry<'w> {
    owner: Option<ResMut<'w, CompactShadowGeometry>>,
    instances: Res<'w, RenderMeshInstances>,
    materials: Res<'w, RenderMaterialInstances>,
    prepared: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    pipelines: Res<'w, PipelineCache>,
    cards: Option<Res<'w, PairedShadowCards>>,
}

impl PrepareLocalShadowGeometry<'_> {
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

    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &mut self,
        view: Entity,
        main: MainEntity,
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
        let Some(full) = LocalShadowGeometry::full(&geometry, stock.id()) else {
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
        owner.local.insert(
            view,
            main,
            PreparedLocalShadowGeometry {
                source,
                desired,
                effective,
                model_generation: Arc::downgrade(&generation),
                fallback: geometry.id,
                batch: batch.clone(),
            },
        );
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
