//! Profitability is a property of the compared recipes for one physical view.
use super::*;
use crate::material::PreparedStandardMask;
use crate::render::mesh::{
    CompactShadowCertificate, CompactShadowLayout, GeneratedCasterTier, ShadowGroupLod,
    ShadowLodCostInput, StaticMeshShadowLods,
};
use bevy_platform::collections::{HashMap, HashSet};
use bevy_render::{
    camera::DirtySpecializations, mesh::allocator::MeshAllocator, render_resource::RenderPipelineId,
};
use std::cell::RefCell;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DrawCost {
    pub(super) stock_draws: usize,
    pub(super) proxy_draws: usize,
    pub(super) stock_indices: u64,
    pub(super) proxy_indices: u64,
}

impl DrawCost {
    pub(super) fn profitable(self) -> bool {
        self.proxy_draws < self.stock_draws && self.proxy_indices < self.stock_indices
    }
}

pub(super) fn log_cost(
    stamp: &ShadowOverlayView,
    receipt: &Arc<ForestDirectionalReceipt>,
    cost: DrawCost,
    cohort: Option<usize>,
) {
    tracing::debug!(target: "mundus_forest_directional_admission",
        frame = stamp.frame, view = ?stamp.view, receipt = ?Arc::as_ptr(receipt), ?cohort,
        stock_draws = cost.stock_draws, proxy_draws = cost.proxy_draws,
        stock_indices = cost.stock_indices, proxy_indices = cost.proxy_indices,
        "directional forest profitability comparison");
}

#[derive(Default)]
pub(super) struct LosingCohort {
    draws: Option<usize>,
    indices: Option<usize>,
}

impl LosingCohort {
    pub(super) fn observe(&mut self, index: usize, before: DrawCost, total: DrawCost) {
        if total.stock_draws - before.stock_draws <= total.proxy_draws - before.proxy_draws {
            self.draws.get_or_insert(index);
        }
        if total.stock_indices - before.stock_indices <= total.proxy_indices - before.proxy_indices
        {
            self.indices.get_or_insert(index);
        }
    }

    pub(super) fn for_total(&self, total: DrawCost) -> Option<usize> {
        if total.stock_draws <= total.proxy_draws {
            self.draws
        } else if total.stock_indices <= total.proxy_indices {
            self.indices
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(super) enum CostRoute {
    Queue,
    Draw,
}

pub(super) struct CostInputs<'w> {
    view: &'w ShadowOverlayView,
    route: CostRoute,
    allocator: &'w MeshAllocator,
    allocator_generation: u64,
    observations: &'w RefCell<CostObservations>,
    meshes: &'w RenderAssets<RenderMesh>,
    materials: &'w ErasedRenderAssets<PreparedMaterial>,
    pipelines: &'w PipelineCache,
    lods: Option<&'w StaticMeshShadowLods>,
    compact: Option<&'w crate::CompactShadowGeometry>,
    paired: Option<&'w PairedShadowCards>,
    dirty: Option<&'w DirtySpecializations>,
    specialized: Option<&'w SpecializedShadowMaterialPipelineCache>,
}

/// Observations belong to one immutable render stage and physical view.
#[derive(Default)]
pub(crate) struct CostObservations {
    meshes: HashMap<AssetId<Mesh>, MeshInput>,
    pipelines: HashMap<CachedRenderPipelineId, PipelineInput>,
    materials: HashMap<AssetId<StandardMaterial>, Option<MaterialInput>>,
}

impl CostObservations {
    pub(super) fn clear(&mut self) {
        self.meshes.clear();
        self.pipelines.clear();
        self.materials.clear();
    }
}

#[derive(Clone, PartialEq)]
struct MeshInput {
    upload: Option<u64>,
    indices: Option<u32>,
    lod: Option<ShadowLodCostInput>,
    compact: Option<(
        Option<GeneratedCasterTier>,
        [Option<CompactShadowCertificate>; 2],
    )>,
    paired: Option<(bool, Option<u32>)>,
    draw_paired: Option<(BufferId, u32, bool)>,
}

type PipelineInput = [Option<RenderPipelineId>; 4];
type MaterialInput = (u32, u32, bool, AlphaMode, Option<PreparedStandardMask>);

impl<'w> CostInputs<'w> {
    pub(super) fn route(&self) -> CostRoute {
        self.route
    }

    pub(super) fn new(
        world: &'w World,
        view: &'w ShadowOverlayView,
        route: CostRoute,
        observations: &'w RefCell<CostObservations>,
    ) -> Option<Self> {
        let allocator = world.get_resource::<MeshAllocator>()?;
        let allocator_generation = allocator.content_generation()?;
        Some(Self {
            view,
            route,
            allocator,
            allocator_generation,
            observations,
            meshes: world.get_resource()?,
            materials: world.get_resource()?,
            pipelines: world.get_resource()?,
            lods: world.get_resource(),
            compact: world.get_resource(),
            paired: world.get_resource(),
            dirty: world.get_resource(),
            specialized: world.get_resource(),
        })
    }

    fn mesh<T>(&self, mesh: AssetId<Mesh>, read: impl FnOnce(&MeshInput) -> T) -> T {
        let mut observations = self.observations.borrow_mut();
        read(
            observations
                .meshes
                .entry(mesh)
                .or_insert_with(|| self.read_mesh(mesh)),
        )
    }

    fn read_mesh(&self, mesh: AssetId<Mesh>) -> MeshInput {
        let indices = self
            .meshes
            .get(mesh)
            .and_then(|mesh| match mesh.buffer_info {
                RenderMeshBufferInfo::Indexed { count, .. } => Some(count),
                _ => None,
            });
        MeshInput {
            upload: self.allocator.mesh_content_generation(mesh),
            indices,
            lod: self
                .lods
                .map(|lods| lods.directional_cost_input(self.view.view, mesh)),
            compact: self
                .compact
                .map(|compact| compact.directional_cost_geometry(mesh)),
            paired: self.paired.map(|cards| {
                (
                    cards.may_own_at_draw(self.view.retained, mesh),
                    indices.and_then(|count| {
                        cards.category_c2_stock_index_floor(self.view.retained, mesh, count)
                    }),
                )
            }),
            draw_paired: (self.route == CostRoute::Draw)
                .then(|| self.paired?.directional_index_input(self.view.view, mesh))
                .flatten(),
        }
    }

    fn pipeline(&self, pipeline: CachedRenderPipelineId) -> PipelineInput {
        *self
            .observations
            .borrow_mut()
            .pipelines
            .entry(pipeline)
            .or_insert_with(|| self.read_pipeline(pipeline))
    }

    fn read_pipeline(&self, pipeline: CachedRenderPipelineId) -> PipelineInput {
        let ready = |id| {
            self.pipelines
                .get_render_pipeline(id)
                .map(RenderPipeline::id)
        };
        [
            ready(pipeline),
            self.compact.and_then(|owner| {
                ready(owner.prepared_variant(pipeline, CompactShadowLayout::Position)?)
            }),
            self.compact
                .and_then(|owner| ready(owner.prepared_opaque_caster_variant(pipeline)?)),
            (self.route == CostRoute::Draw)
                .then(|| ready(self.paired?.cached_variant(pipeline)?))
                .flatten(),
        ]
    }

    fn compact_error(&self) -> Option<(f64, bool)> {
        self.compact
            .and_then(|compact| compact.directional_error(self.view.view))
    }

    fn group_lods<'a>(
        &self,
        members: &'a MainEntityHashMap<StockBinding>,
    ) -> impl Iterator<Item = (MainEntity, &'w ShadowGroupLod)> + 'a
    where
        'w: 'a,
    {
        let groups = self
            .lods
            .map(|lods| &lods.directional_selection(self.view.view).0.groups);
        groups
            .filter(|groups| !groups.is_empty())
            .into_iter()
            .flat_map(move |groups| {
                members
                    .keys()
                    .filter_map(move |&main| Some((main, groups.get(&main)?)))
            })
    }

    fn same_specializations(&self, members: &MainEntityHashMap<StockBinding>) -> bool {
        let Some(dirty) = self.dirty else { return true };
        let wipe = dirty.must_wipe_specializations_for_view(self.view.retained);
        if !wipe && dirty.changed_renderables.is_empty() && dirty.removed_renderables.is_empty() {
            return true;
        }
        let specialized = self
            .specialized
            .and_then(|cache| cache.get(&self.view.retained));
        let same = |main, binding: &StockBinding| {
            specialized
                .and_then(|current| current.get(main))
                .is_some_and(|current| current.0 == binding.pipeline)
        };
        if wipe {
            members.iter().all(|(main, binding)| same(main, binding))
        } else if dirty.changed_renderables.len() + dirty.removed_renderables.len() < members.len()
        {
            dirty
                .iter_to_despecialize()
                .all(|main| members.get(main).is_none_or(|binding| same(main, binding)))
        } else {
            members.iter().all(|(main, binding)| {
                (!dirty.changed_renderables.contains(main)
                    && !dirty.removed_renderables.contains(main))
                    || same(main, binding)
            })
        }
    }

    fn material(&self, material: AssetId<StandardMaterial>) -> Option<MaterialInput> {
        *self
            .observations
            .borrow_mut()
            .materials
            .entry(material)
            .or_insert_with(|| self.read_material(material))
    }

    fn read_material(&self, material: AssetId<StandardMaterial>) -> Option<MaterialInput> {
        let material = self.materials.get(material.untyped())?;
        Some((
            material.binding.group.0,
            material.binding.slot.0,
            material.properties.shadows_enabled,
            material.properties.alpha_mode,
            material.standard_shadow_mask(),
        ))
    }
}

/// Stock inputs are shared by many draws. Capture their distinct identities
/// during the comparison and observe them without keeping model rows resident.
#[derive(Default)]
pub(super) struct CostProbe {
    stock: HashSet<AssetId<Mesh>>,
    proxy: HashSet<AssetId<Mesh>>,
    pipelines: HashSet<CachedRenderPipelineId>,
    materials: HashSet<AssetId<StandardMaterial>>,
    bindings: MainEntityHashMap<StockBinding>,
    pub(super) part_indices: Vec<u64>,
}

impl CostProbe {
    pub(super) fn stock(
        &mut self,
        main: MainEntity,
        source: OpaqueShadowSource,
        effective: AssetId<Mesh>,
        pipeline: CachedRenderPipelineId,
    ) {
        self.stock.extend([source.mesh, effective]);
        self.pipelines.insert(pipeline);
        self.materials.insert(source.material);
        self.bindings.insert(
            main,
            StockBinding {
                effective,
                pipeline,
            },
        );
    }

    pub(super) fn proxy(&mut self, mesh: AssetId<Mesh>) {
        self.proxy.insert(mesh);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StockBinding {
    effective: AssetId<Mesh>,
    pipeline: CachedRenderPipelineId,
}

#[derive(Clone)]
pub(super) struct RetainedCost {
    pub(super) cost: DrawCost,
    pub(super) cohort: Option<usize>,
    pub(super) part_indices: Arc<[u64]>,
    bindings: Arc<MainEntityHashMap<StockBinding>>,
}

impl RetainedCost {
    pub(super) fn matches_stock(
        &self,
        main: MainEntity,
        effective: AssetId<Mesh>,
        pipeline: CachedRenderPipelineId,
    ) -> bool {
        self.bindings.get(&main)
            == Some(&StockBinding {
                effective,
                pipeline,
            })
    }
}

pub(super) struct Compared {
    view: ShadowOverlayView,
    route: CostRoute,
    groups: Box<[Weak<ForestDirectionalGroup>]>,
    stock: Box<[(AssetId<Mesh>, MeshInput)]>,
    proxy: Box<[(AssetId<Mesh>, Option<u64>)]>,
    proxy_generation: AtomicU64,
    pipelines: Box<[(CachedRenderPipelineId, PipelineInput)]>,
    materials: Box<[(AssetId<StandardMaterial>, Option<MaterialInput>)]>,
    group_lods: MainEntityHashMap<ShadowGroupLod>,
    compact_error: Option<(f64, bool)>,
    result: RetainedCost,
}

pub(super) struct Comparison {
    proof: Arc<Compared>,
    committed: bool,
}

impl Comparison {
    fn new(proof: Compared) -> Self {
        Self {
            proof: Arc::new(proof),
            committed: false,
        }
    }
}

impl Compared {
    fn new(
        inputs: &CostInputs<'_>,
        route: CostRoute,
        selection: &ForestDirectionalSelection,
        probe: CostProbe,
        cost: DrawCost,
        cohort: Option<usize>,
    ) -> Self {
        let group_lods: MainEntityHashMap<_> = inputs
            .group_lods(&probe.bindings)
            .map(|(main, lod)| (main, lod.clone()))
            .collect();
        let mut stock = probe.stock;
        let mut alternatives = Vec::new();
        for &mesh in &stock {
            inputs.mesh(mesh, |input| {
                if let Some(lod) = &input.lod {
                    alternatives.extend(lod.mesh);
                    alternatives.extend(lod.opaque);
                    if let Some(family) = &lod.family {
                        alternatives.extend(family.iter().filter_map(|tier| tier.mesh));
                    }
                }
            });
        }
        stock.extend(alternatives);
        stock.extend(group_lods.values().map(ShadowGroupLod::target));
        Self {
            view: inputs.view.clone(),
            route,
            groups: selection.groups.iter().map(Arc::downgrade).collect(),
            stock: stock
                .into_iter()
                .map(|id| (id, inputs.mesh(id, Clone::clone)))
                .collect(),
            proxy: probe
                .proxy
                .into_iter()
                .map(|id| (id, inputs.allocator.mesh_content_generation(id)))
                .collect(),
            proxy_generation: AtomicU64::new(inputs.allocator_generation),
            pipelines: probe
                .pipelines
                .into_iter()
                .map(|id| (id, inputs.pipeline(id)))
                .collect(),
            materials: probe
                .materials
                .into_iter()
                .map(|id| (id, inputs.material(id)))
                .collect(),
            group_lods,
            compact_error: inputs.compact_error(),
            result: RetainedCost {
                cost,
                cohort,
                part_indices: probe.part_indices.into(),
                bindings: Arc::new(probe.bindings),
            },
        }
    }

    fn current(&self, inputs: &CostInputs<'_>) -> bool {
        self.view.same_layout(inputs.view)
            && self.compact_error == inputs.compact_error()
            && self
                .stock
                .iter()
                .all(|(id, old)| inputs.mesh(*id, |live| old == live))
            && self
                .pipelines
                .iter()
                .all(|(id, old)| *old == inputs.pipeline(*id))
            && self
                .materials
                .iter()
                .all(|(id, old)| *old == inputs.material(*id))
            && inputs.same_specializations(&self.result.bindings)
            && self.group_lods_current(inputs)
            && self.proxy_current(inputs)
    }

    fn proxy_current(&self, inputs: &CostInputs<'_>) -> bool {
        let generation = inputs.allocator_generation;
        if self.proxy_generation.load(Ordering::Relaxed) == generation {
            return true;
        }
        let current = self.proxy.iter().all(|(id, old)| {
            let live = inputs.allocator.mesh_content_generation(*id);
            // Reclaiming an unneeded proxy preserves the authored cost.
            (self.result.cohort.is_some() && live.is_none()) || *old == live
        });
        if current {
            self.proxy_generation.store(generation, Ordering::Relaxed);
        }
        current
    }

    fn group_lods_current(&self, inputs: &CostInputs<'_>) -> bool {
        let mut count = 0;
        let unchanged = inputs.group_lods(&self.result.bindings).all(|(id, lod)| {
            count += 1;
            self.group_lods.get(&id) == Some(lod)
        });
        unchanged && count == self.group_lods.len()
    }

    fn matches_selection(&self, selection: &ForestDirectionalSelection) -> bool {
        self.groups.len() == selection.groups.len()
            && self
                .groups
                .iter()
                .zip(&selection.groups)
                .all(|(old, live)| std::ptr::eq(old.as_ptr(), Arc::as_ptr(live)))
    }
}

impl ForestDirectionalReceipt {
    /// Physical clip used by the retained loss. An old loss is inapplicable
    /// once the renderer invalidates its comparison.
    pub fn current_loss(&self) -> Option<(usize, [u32; 16])> {
        let cohort = self.unprofitable_cohort()?;
        let comparison = self
            .comparison
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        comparison
            .as_ref()
            .filter(|proof| proof.committed && proof.proof.result.cohort == Some(cohort))
            .map(|entry| (cohort, entry.proof.view.clip_from_world))
    }

    pub(super) fn commit_loss(&self, cohort: usize) {
        let mut comparison = self
            .comparison
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(proof) = comparison
            .as_mut()
            .filter(|entry| entry.proof.result.cohort == Some(cohort))
        {
            proof.committed = true;
        }
    }

    pub(super) fn compared_scope(&self) -> Option<(RetainedViewEntity, CostRoute)> {
        self.comparison
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|entry| (entry.proof.view.retained, entry.proof.route))
    }

    pub(super) fn forget_changed_cost(
        &self,
        inputs: &CostInputs<'_>,
        eligible: bool,
        exact: Option<&CoveredShadowCasters>,
    ) {
        let Some(proof) = self.comparison_snapshot() else {
            return;
        };
        if proof.route == inputs.route
            && (!eligible
                || !proof.current(inputs)
                || exact.is_some_and(|covered| {
                    proof
                        .result
                        .bindings
                        .keys()
                        .any(|main| covered.contains_key(main))
                }))
        {
            self.replace_comparison(Some(&proof), None);
        }
    }

    fn comparison_snapshot(&self) -> Option<Arc<Compared>> {
        self.comparison
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|entry| entry.proof.clone())
    }

    // Only the render stage that inspected this snapshot may withdraw it.
    // The shared lock protects publication and loss commit, with no dependency walk.
    fn replace_comparison(&self, expected: Option<&Arc<Compared>>, next: Option<Comparison>) {
        let removed = {
            let mut current = self
                .comparison
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if expected.is_some_and(|expected| {
                current
                    .as_ref()
                    .is_none_or(|entry| !Arc::ptr_eq(expected, &entry.proof))
            }) {
                return;
            }
            std::mem::replace(&mut *current, next)
        };
        drop(removed);
    }

    pub(super) fn retained_cost(
        &self,
        inputs: &CostInputs<'_>,
        route: CostRoute,
        selection: &ForestDirectionalSelection,
    ) -> Option<RetainedCost> {
        let proof = self.comparison_snapshot()?;
        (proof.route == route && proof.matches_selection(selection) && proof.current(inputs))
            .then(|| proof.result.clone())
    }

    pub(super) fn clear_comparison(&self) {
        self.replace_comparison(None, None);
    }

    pub(super) fn remember_cost(
        &self,
        inputs: &CostInputs<'_>,
        route: CostRoute,
        selection: &ForestDirectionalSelection,
        probe: CostProbe,
        cost: DrawCost,
        cohort: Option<usize>,
    ) {
        let proof = Compared::new(inputs, route, selection, probe, cost, cohort);
        self.replace_comparison(None, Some(Comparison::new(proof)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_c3_cost_is_a_loss_even_with_lower_draw_count() {
        let cost = DrawCost {
            stock_draws: 102,
            proxy_draws: 20,
            stock_indices: 85_728,
            proxy_indices: 93_072,
        };
        let mut cohorts = LosingCohort::default();
        cohorts.observe(0, DrawCost::default(), cost);
        assert!(!cost.profitable());
        assert_eq!(cohorts.for_total(cost), Some(0));
    }

    fn loss(projection: [u32; 16]) -> Compared {
        let eye = Entity::PLACEHOLDER;
        Compared {
            view: ShadowOverlayView {
                view: eye,
                retained: RetainedViewEntity::new(eye.into(), Some(eye.into()), 3),
                frame: 6,
                stock_texture: TextureId::new(),
                layer: 3,
                light_index: 0,
                size: [64; 2],
                clip_from_world: projection,
                depth_bias: 0,
                normal_bias: 0,
            },
            route: CostRoute::Queue,
            groups: Box::new([]),
            stock: Box::new([]),
            proxy: Box::new([]),
            proxy_generation: AtomicU64::new(0),
            pipelines: Box::new([]),
            materials: Box::new([]),
            group_lods: MainEntityHashMap::default(),
            compact_error: None,
            result: RetainedCost {
                cost: DrawCost::default(),
                cohort: Some(0),
                part_indices: Arc::new([]),
                bindings: Arc::default(),
            },
        }
    }

    #[test]
    fn only_the_committed_comparison_can_publish_a_loss_projection() {
        let receipt = ForestDirectionalReceipt::default();
        receipt.replace_comparison(None, Some(Comparison::new(loss([1; 16]))));
        assert_eq!(receipt.current_loss(), None);
        receipt.decline_unprofitable(6, 0);
        assert_eq!(receipt.current_loss(), Some((0, [1; 16])));

        receipt.replace_comparison(None, Some(Comparison::new(loss([2; 16]))));
        assert_eq!(receipt.current_loss(), None);
        receipt.decline_unprofitable(7, 0);
        assert_eq!(receipt.current_loss(), Some((0, [2; 16])));
        receipt.record(6);
        assert_eq!(receipt.current_loss(), Some((0, [2; 16])));
        receipt.refuse(8);
        assert_eq!(receipt.current_loss(), None);
    }

    #[test]
    fn stale_validation_does_not_withdraw_new_comparison() {
        let receipt = ForestDirectionalReceipt::default();
        receipt.replace_comparison(None, Some(Comparison::new(loss([1; 16]))));
        let previous = receipt.comparison_snapshot().unwrap();
        assert!(receipt.comparison.try_lock().is_ok());
        receipt.replace_comparison(None, Some(Comparison::new(loss([2; 16]))));
        receipt.decline_unprofitable(7, 0);
        receipt.replace_comparison(Some(&previous), None);
        assert_eq!(receipt.current_loss(), Some((0, [2; 16])));
    }
}
