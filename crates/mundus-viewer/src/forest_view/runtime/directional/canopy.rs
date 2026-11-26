//! Bind prepared regional geometry to a complete, current stock roster.

use super::*;
use bevy::{
    camera::primitives::Aabb,
    ecs::{entity::EntityHashMap, system::SystemParam},
    light::shadow_spatial::ShadowReceiverRegion,
    pbr::{
        ForestCanopyAlpha, ForestCanopyMaskBinding, ForestCanopyRoster, ForestCanopySource,
        ForestDirectionalCanopy, ForestDirectionalCanopyOffer, PreparedStandardMask,
        StaticMeshCanonicalRows,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_world::{
    WorldError,
    hlod::{HlodRequest, forest_canopy::ForestCanopyProxy},
};
use std::{
    mem::size_of_val,
    sync::{
        Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::memory::{BackingKind, Consumer, Lease, Memory};

use super::super::super::upper::{Material, material_from_bucket};
use super::super::{canonical::CanonicalSlabs, driver::stable_root, source::SourceRoster};

#[derive(Default)]
pub(super) struct Regions {
    plans: BTreeMap<HlodNode, Arc<Plan>>,
    views: BTreeMap<DirectionalForestPass, Vec<Arc<Plan>>>,
}

impl Regions {
    pub(super) fn begin(&mut self) {
        self.views.clear();
    }

    pub(super) fn select(
        &mut self,
        view: DirectionalForestView,
        bands: HlodDistanceBands,
        input: &Inputs<'_>,
        demand: &mut Demand,
    ) {
        if !view.pass.is_main() || view.pass.cascade != 3 {
            return;
        }
        if !input.canopies.enabled() {
            self.plans.clear();
            return;
        }
        self.plans.retain(|node, plan| {
            plan.product.request() == input.tiers.request
                && input.canopies.accepts(&plan.product)
                && input
                    .canopies
                    .ready(input.tiers, *node)
                    .is_none_or(|current| current.fingerprint() == plan.product.fingerprint())
                && plan.source.matches_window(input.tiers)
                && plan.source.current(input.stream, input.tiers.request)
        });
        let eligible = |bounds: Bounds, retained: bool| {
            view.intersects(bounds)
                && HlodDistance::to_bounds(view.position, bounds).is_ok_and(|distance| {
                    bands
                        .band(HlodLevel::Cell256)
                        .wants_proxy(distance, retained)
                })
        };
        for (&node, tier) in input.tiers.plans {
            if self.plans.contains_key(&node) {
                continue;
            }
            let Some(bounds) = tier.bounds() else {
                continue;
            };
            if !eligible(bounds, false) {
                continue;
            }
            let Some(product) = input.canopies.ready(input.tiers, node) else {
                if input.canopies.needs_fit(input.tiers, node) {
                    demand.canopies.push(node);
                }
                continue;
            };
            let root = stable_root(node);
            let Some(shape) = SourceShape::proxies(root, [node], input.tiers) else {
                continue;
            };
            demand.slabs.extend(shape.requests());
            if let Some(plan) = Plan::new(root, product, &shape, input).map(Arc::new) {
                self.plans.insert(node, plan);
            }
        }
        demand
            .canopies
            .sort_unstable_by_key(|node| (std::cmp::Reverse(node.level()), *node));
        demand.canopies.dedup();
        let offered = self.views.entry(view.pass).or_default();
        offered.extend(self.plans.values().filter_map(|plan| {
            let retained = plan.receipt.frame().is_some();
            eligible(plan.bounds, retained).then(|| plan.clone())
        }));
        offered.sort_unstable_by_key(|plan| {
            let node = plan.product.node();
            (std::cmp::Reverse(node.level()), node)
        });
    }

    pub(super) fn current(&self, pass: DirectionalForestPass) -> impl Iterator<Item = &Arc<Plan>> {
        self.views.get(&pass).into_iter().flatten()
    }

    pub(super) fn applied(&self, tier: HlodNode) -> usize {
        self.views
            .values()
            .flatten()
            .filter(|plan| is_in_tier(plan.product.node(), tier) && plan.receipt.frame().is_some())
            .count()
    }
}

pub(super) struct Plan {
    pub(super) product: Arc<ForestCanopyProxy>,
    bounds: Bounds,
    source: SourceRoster,
    recipes: Vec<Material>,
    logical: Vec<StaticMeshCanonicalRows>,
    pub(super) receipt: Arc<ForestDirectionalReceipt>,
}

impl Plan {
    fn new(
        root: HlodNode,
        product: Arc<ForestCanopyProxy>,
        shape: &SourceShape,
        input: &Inputs<'_>,
    ) -> Option<Self> {
        let tier = input.tiers.plans.get(&product.node())?;
        if tier.request() != product.request() {
            return None;
        }
        let basis = CanonicalSlabs::from_receipts(root, input.tiers, tier.slabs().iter().copied())?;
        let source = input
            .source
            .roster(shape, &basis, input.stream, input.tiers.request)?;
        let mut recipes = Vec::new();
        let mut logical = Vec::new();
        for &ordinal in &product.source_draws {
            let draw = tier.draws().get(ordinal as usize)?;
            let run = draw.runs.first()?;
            let slab = tier.slabs().get(run.slab as usize)?;
            let slab = HlodNode::new(HlodLevel::Cell256, slab.cell).ok()?;
            let bucket = input
                .tiers
                .slabs
                .get(&slab)?
                .packet()
                .buckets()
                .iter()
                .find(|bucket| {
                    bucket.parent.rows.start <= run.rows.start
                        && bucket.parent.rows.end >= run.rows.end
                        && bucket.material_fingerprint == draw.binding.material
                })?;
            recipes.push(material_from_bucket(bucket, input.index)?);
            logical.push(
                basis.rows(
                    draw.runs
                        .iter()
                        .map(|run| (&tier.slabs()[run.slab as usize], run.rows.clone())),
                )?,
            );
        }
        Some(Self {
            product,
            bounds: tier.bounds()?,
            source,
            recipes,
            logical,
            receipt: Arc::default(),
        })
    }

    pub(super) fn offer(
        &self,
        view: DirectionalForestView,
        receivers: Option<&dyn ShadowReceiverRegion>,
        live: &capture::Live,
        layers: &RenderLayers,
        payload: &mut Loaded,
        memory: &Memory,
        changes: &mut SourceBindings,
    ) -> Result<ForestDirectionalCanopyOffer, Rejection> {
        let proxy = &self.product;
        let mesh = &proxy.mesh;
        let bounds = Bounds {
            min: core::array::from_fn(|axis| mesh.origin[axis] + mesh.bounds.min[axis]),
            max: core::array::from_fn(|axis| mesh.origin[axis] + mesh.bounds.max[axis]),
        };
        if proxy.request() != live.request {
            return Err(Rejection::RequestChanged);
        }
        if !view.intersects(bounds)
            || receivers.is_some_and(|receivers| {
                [self.bounds, bounds].into_iter().any(|bounds| {
                    receivers.outside(&Aabb::from_min_max(bounds.min.into(), bounds.max.into()))
                })
            })
        {
            return Err(Rejection::ProxyOutsideFrustum);
        }
        let canopy = match &payload.binding {
            Some(binding) if binding.current(self, live, layers)? => binding.clone(),
            _ => {
                let binding = Arc::new(self.capture(live, layers, payload, memory)?);
                for member in binding.sources().iter().flat_map(|cohort| &cohort.members) {
                    changes.watch(member.main.id(), &binding.current);
                }
                payload.binding = Some(binding.clone());
                binding
            }
        };
        let node = proxy.node();
        let width = i128::from(node.level().width_meters());
        let [x, z] = node.xz();
        let min = [x.checked_mul(width), z.checked_mul(width)];
        let [Some(x), Some(z)] = min else {
            return Err(Rejection::Coverage);
        };
        let [Some(end_x), Some(end_z)] = [x.checked_add(width), z.checked_add(width)] else {
            return Err(Rejection::Coverage);
        };
        Ok(ForestDirectionalCanopyOffer {
            eye: view.pass.eye.into(),
            sun: view.pass.sun.into(),
            clip_from_world: view.clip_from_world,
            cell: [[x, z], [end_x, end_z]],
            canopy,
        })
    }

    fn capture(
        &self,
        live: &capture::Live,
        layers: &RenderLayers,
        payload: &Loaded,
        memory: &Memory,
    ) -> Result<Binding, Rejection> {
        let mut pages = Vec::new();
        if !self
            .source
            .visit_binding_revisions(live.stream, live.request, |root, revision| {
                pages.push((root, revision));
                true
            })
        {
            return Err(Rejection::StockRoster);
        }
        let pages = pages.into_boxed_slice();
        // At most one mesh slot per member and one cohort per authored material.
        let source_count = self.source.covered.len();
        let upper = binding_bytes(
            pages.len(),
            source_count,
            source_count,
            source_count,
            layers,
        )
        .ok_or(Rejection::SourceMemory)?;
        let mut lease = memory
            .account(Consumer::Shadow, BackingKind::Dedicated)
            .reserve_staged(0, upper, 0)
            .ok_or(Rejection::SourceMemory)?;
        let mut mesh_slots = Vec::new();
        let mut by_material = BTreeMap::<_, Vec<_>>::new();
        let (stock, draws) = self
            .source
            .canopy_stock(&self.logical, live.stream, live.request)
            .ok_or(Rejection::StockRoster)?;
        let stock = ForestCanopyRoster::new(stock, &self.logical).ok_or(Rejection::Coverage)?;
        let stock_count = draws.len();
        let mut recipes = BTreeMap::new();
        for (draw, ordinal) in draws {
            let mut recipe = self.recipes[ordinal];
            if let Some((_, alpha, textures)) = draw.surface {
                recipe.alpha = alpha;
                recipe.textures = textures;
            }
            if recipes
                .insert(draw.material, recipe)
                .is_some_and(|old: Material| {
                    old.alpha != recipe.alpha || old.textures != recipe.textures
                })
            {
                return Err(Rejection::MaterialRasterChanged(draw.material));
            }
            let slot = draw
                .mesh_slot
                .ok_or(Rejection::SourceMeshSlot(draw.entity))?;
            if live.geometry.shadow_mesh_bytes_tainted(slot) {
                return Err(Rejection::TaintedMesh(slot));
            }
            mesh_slots.push(slot);
            let poses = draw.poses.ok_or(Rejection::SourcePoses(draw.entity))?;
            let source = OpaqueShadowSource {
                // An unresolved mesh still owns the page's authenticated authored rows.
                mesh: draw.mesh.unwrap_or_default(),
                material: draw.material,
                members: draw.instances,
            };
            let render = capture::stock_render_with_layers(
                live.stock,
                draw.entity,
                &poses,
                source,
                Some(layers),
            )
            .map_err(Rejection::Stock)?;
            by_material
                .entry(draw.material)
                .or_default()
                .push(ForestShadowMember {
                    main: draw.entity.into(),
                    render,
                    source,
                    poses: Some(poses),
                });
        }
        let sources = by_material
            .into_iter()
            .map(|(material, members)| {
                let alpha = alpha_binding(recipes[&material], material, live)?;
                Ok(ForestCanopySource {
                    members: members.into_boxed_slice(),
                    alpha,
                    layers: layers.clone(),
                })
            })
            .collect::<Result<Box<[_]>, Rejection>>()?;
        let proxy = &self.product;
        let mesh = &proxy.mesh;
        let cohort_count = sources.len();
        let canopy = ForestDirectionalCanopy::new(
            sources,
            &stock,
            proxy.fingerprint().digest,
            payload.bytes.clone(),
            mesh.vertices,
            mesh.indices,
            proxy.quality.min_world_units_per_texel,
            proxy.quality.light_elevation_degrees,
            self.receipt.clone(),
        )
        .ok_or(Rejection::Coverage)?;
        mesh_slots.sort_unstable();
        mesh_slots.dedup();
        let mesh_slots = mesh_slots.into_boxed_slice();
        let retained = binding_bytes(
            pages.len(),
            mesh_slots.len(),
            stock_count,
            cohort_count,
            layers,
        )
        .ok_or(Rejection::SourceMemory)?;
        lease.confirm_upload(retained, 0);
        debug!(
            node = ?proxy.node(),
            sources = stock_count,
            pages = pages.len(),
            mesh_slots = mesh_slots.len(),
            retained_bytes = retained,
            "captured regional canopy source bindings"
        );
        Ok(Binding {
            canopy,
            current: Arc::new(AtomicBool::new(true)),
            materials: recipes,
            pages,
            mesh_slots,
            _sources: lease,
            _body: payload.lease.clone(),
        })
    }
}

fn alpha_binding(
    recipe: Material,
    material: AssetId<StandardMaterial>,
    live: &capture::Live,
) -> Result<ForestCanopyAlpha, Rejection> {
    let actual = live
        .materials
        .get(material)
        .ok_or(Rejection::SourceMaterial(material))?;
    let cutoff = match recipe.alpha {
        mundus_world::BaseAlpha::Opaque {}
            if actual.alpha_mode == AlphaMode::Opaque
                && actual.cull_mode == Some(bevy::render::render_resource::Face::Back)
                && !actual.double_sided
                && actual.depth_map.is_none()
                && actual.diffuse_transmission == 0.
                && actual.specular_transmission == 0.
                && actual.depth_bias == 0. =>
        {
            return Ok(ForestCanopyAlpha::Opaque);
        }
        mundus_world::BaseAlpha::Mask { cutoff } => cutoff,
        _ => return Err(Rejection::MaterialRasterChanged(material)),
    };
    if actual.depth_bias != 0. {
        return Err(Rejection::MaterialRasterChanged(material));
    }
    if PreparedStandardMask::raster_cutoff(actual) != Some(cutoff.to_bits()) {
        return Err(Rejection::MaterialRasterChanged(material));
    }
    let binding = match (
        recipe.textures.base_color(),
        actual.base_color_texture.as_ref(),
    ) {
        (Some(slot), Some(image)) => live
            .textures
            .shadow_mask_binding(slot, image.id(), live.white_placeholder_current)
            .map_err(|error| match error {
                crate::texture::ShadowMaskBindingError::Foreign => {
                    Rejection::MaterialTextureChanged(material)
                }
                crate::texture::ShadowMaskBindingError::Tainted => Rejection::TaintedImage(slot),
                crate::texture::ShadowMaskBindingError::UntrustedPlaceholder => {
                    Rejection::UntrustedPlaceholder
                }
            })?,
        (None, None) => ForestCanopyMaskBinding::Solid,
        _ => return Err(Rejection::MaterialTextureChanged(material)),
    };
    Ok(ForestCanopyAlpha::Mask {
        cutoff_bits: cutoff.to_bits(),
        binding,
    })
}

// Count boxed slices at their final length. Layer words include any inline words
// so the charge also covers views whose RenderLayers spills onto the heap.
fn binding_bytes(
    pages: usize,
    slots: usize,
    members: usize,
    cohorts: usize,
    layers: &RenderLayers,
) -> Option<u64> {
    let cohort_size = size_of::<ForestCanopySource>().checked_add(size_of_val(layers.bits()))?;
    let bytes = [
        size_of::<Binding>() + ARC_COUNTS,
        size_of::<(Entity, u64)>().checked_mul(pages)?,
        size_of::<usize>().checked_mul(slots)?,
        source_binding_bytes().checked_mul(members)?,
        cohort_size.checked_mul(cohorts)?,
    ]
    .into_iter()
    .try_fold(0usize, usize::checked_add)?;
    u64::try_from(bytes).ok()
}

const ARC_COUNTS: usize = 2 * size_of::<usize>();

fn source_binding_bytes() -> usize {
    // Allow hash-table capacity for the immutable region map, the cached
    // view union and the extraction watcher keyed by source entity.
    size_of::<ForestShadowMember>()
        + 4 * size_of::<(Entity, Entity)>()
        + 2 * size_of::<(Entity, Vec<Weak<AtomicBool>>)>()
        + 4 * size_of::<Weak<AtomicBool>>()
}

struct Binding {
    canopy: ForestDirectionalCanopy,
    current: Arc<AtomicBool>,
    materials: BTreeMap<AssetId<StandardMaterial>, Material>,
    pages: Box<[(Entity, u64)]>,
    mesh_slots: Box<[usize]>,
    _sources: Lease,
    _body: Arc<Lease>,
}

#[derive(Default)]
pub(super) struct SourceBindings(EntityHashMap<Vec<Weak<AtomicBool>>>);

impl SourceBindings {
    fn watch(&mut self, source: Entity, current: &Arc<AtomicBool>) {
        let watchers = self.0.entry(source).or_default();
        watchers.retain(|watcher| watcher.strong_count() != 0);
        watchers.push(Arc::downgrade(current));
    }

    fn invalidate(&mut self, source: Entity) {
        if let Some(bindings) = self.0.remove(&source) {
            for binding in bindings.into_iter().filter_map(|binding| binding.upgrade()) {
                binding.store(false, Ordering::Relaxed);
            }
        }
    }
}

type StockChanges = (
    With<StaticMeshInstances>,
    Or<(
        Changed<RenderEntity>,
        Changed<StaticMeshInstances>,
        Changed<GlobalTransform>,
        Changed<InheritedVisibility>,
        Changed<Mesh3d>,
        Changed<MeshMaterial3d<StandardMaterial>>,
        Changed<RenderLayers>,
        Added<NotShadowCaster>,
        Added<NoCpuCulling>,
        Added<VisibilityRange>,
        Added<SkinnedMesh>,
        Added<MeshMorphWeights>,
    )>,
);

#[derive(SystemParam)]
pub(super) struct SourceChanges<'w, 's> {
    changed: Extract<'w, 's, Query<'static, 'static, Entity, StockChanges>>,
    render: Extract<'w, 's, RemovedComponents<'static, 'static, RenderEntity>>,
    rows: Extract<'w, 's, RemovedComponents<'static, 'static, StaticMeshInstances>>,
    transform: Extract<'w, 's, RemovedComponents<'static, 'static, GlobalTransform>>,
    visibility: Extract<'w, 's, RemovedComponents<'static, 'static, InheritedVisibility>>,
    mesh: Extract<'w, 's, RemovedComponents<'static, 'static, Mesh3d>>,
    material:
        Extract<'w, 's, RemovedComponents<'static, 'static, MeshMaterial3d<StandardMaterial>>>,
    layers: Extract<'w, 's, RemovedComponents<'static, 'static, RenderLayers>>,
}

impl SourceChanges<'_, '_> {
    pub(super) fn apply(&mut self, bindings: &mut SourceBindings, frame: u32) {
        let removed = self
            .render
            .read()
            .chain(self.rows.read())
            .chain(self.transform.read())
            .chain(self.visibility.read())
            .chain(self.mesh.read())
            .chain(self.material.read())
            .chain(self.layers.read());
        if !bindings.0.is_empty() {
            for source in self.changed.iter().chain(removed) {
                bindings.invalidate(source);
            }
            if frame.is_multiple_of(64) {
                bindings.0.retain(|_, watchers| {
                    watchers.retain(|binding| binding.strong_count() != 0);
                    !watchers.is_empty()
                });
            }
        }
    }
}

impl std::ops::Deref for Binding {
    type Target = ForestDirectionalCanopy;

    fn deref(&self) -> &Self::Target {
        &self.canopy
    }
}

impl Binding {
    fn current(
        &self,
        plan: &Plan,
        live: &capture::Live,
        layers: &RenderLayers,
    ) -> Result<bool, Rejection> {
        let mut pages = self.pages.iter();
        if !self.current.load(Ordering::Relaxed)
            || !Arc::ptr_eq(&plan.receipt, &self.canopy.receipt)
            || !plan
                .source
                .visit_binding_revisions(live.stream, live.request, |root, revision| {
                    pages.next() == Some(&(root, revision))
                })
            || pages.next().is_some()
        {
            return Ok(false);
        }
        for &slot in &self.mesh_slots {
            if live.geometry.shadow_mesh_bytes_tainted(slot) {
                return Err(Rejection::TaintedMesh(slot));
            }
        }
        for cohort in self.canopy.sources() {
            let material = cohort.members[0].source.material;
            if &cohort.layers != layers
                || cohort.alpha != alpha_binding(self.materials[&material], material, live)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rejection {
    RequestChanged,
    ProxyOutsideFrustum,
    StockRoster,
    SourceMemory,
    SourceMeshSlot(Entity),
    TaintedMesh(usize),
    SourcePoses(Entity),
    Stock(capture::Rejection),
    SourceMaterial(AssetId<StandardMaterial>),
    MaterialRasterChanged(AssetId<StandardMaterial>),
    MaterialTextureChanged(AssetId<StandardMaterial>),
    TaintedImage(usize),
    UntrustedPlaceholder,
    Coverage,
}

#[derive(Default)]
pub(in crate::forest_view::runtime) struct Loader {
    generation: Option<HlodRequest>,
    worker: Option<([u8; 32], Task<Result<Loaded, WorldError>>)>,
    loaded: BTreeMap<[u8; 32], Loaded>,
    failed: BTreeSet<[u8; 32]>,
}

pub(super) struct Loaded {
    bytes: Arc<[u8]>,
    binding: Option<Arc<Binding>>,
    lease: Arc<Lease>,
}

impl Loader {
    pub(super) fn begin(&mut self, request: HlodRequest) {
        if self.generation != Some(request) {
            *self = Self {
                generation: Some(request),
                ..Self::default()
            };
        }
        if let Some((key, worker)) = &mut self.worker
            && let Some(result) = block_on(poll_once(worker))
        {
            let key = *key;
            self.worker = None;
            match result {
                Ok(loaded) => {
                    debug!(canopy = ?key, bytes = loaded.bytes.len(), "regional canopy payload ready");
                    self.loaded.insert(key, loaded);
                }
                Err(error) => {
                    debug!(canopy = ?key, %error, "regional canopy payload unavailable");
                    self.failed.insert(key);
                }
            }
        }
    }

    pub(super) fn loaded(&mut self, product: &ForestCanopyProxy) -> Option<&mut Loaded> {
        self.loaded.get_mut(&product.fingerprint().digest)
    }

    pub(super) fn request(
        &mut self,
        startup: &ForestTierStartup,
        memory: &Memory,
        demand: Vec<Arc<ForestCanopyProxy>>,
    ) {
        let account = memory.account(Consumer::Shadow, BackingKind::Dedicated);
        if account.pressure() > 0 {
            let wanted: BTreeSet<_> = demand
                .iter()
                .map(|proxy| proxy.fingerprint().digest)
                .collect();
            self.loaded.retain(|key, _| wanted.contains(key));
        }
        if self.worker.is_some() || account.pressure() > 0 {
            return;
        }
        for proxy in demand {
            let key = proxy.fingerprint().digest;
            if self.loaded.contains_key(&key) || self.failed.contains(&key) {
                continue;
            }
            let bytes = proxy.mesh.body.len;
            // The body lease outlives eviction while the renderer still holds an offer.
            let overhead = (size_of::<Lease>() + ARC_COUNTS) as u64;
            let Some(host_peak) = bytes
                .checked_mul(3)
                .and_then(|peak| peak.checked_add(overhead))
            else {
                continue;
            };
            let Some(mut lease) = account.reserve_staged(0, host_peak, 0) else {
                continue;
            };
            let reader = startup.canopy_reader();
            self.worker = Some((
                key,
                IoTaskPool::get().spawn(async move {
                    let geometry = reader.read(&proxy)?;
                    let mut data = Vec::with_capacity(bytes as usize);
                    for position in geometry.positions {
                        for (offset, origin) in position.into_iter().zip(proxy.mesh.origin) {
                            let position = offset + origin;
                            if !position.is_finite() {
                                return Err(WorldError::Invalid(
                                    "regional canopy world position is out of range".into(),
                                ));
                            }
                            data.extend_from_slice(&position.to_le_bytes());
                        }
                    }
                    for index in geometry.indices {
                        data.extend_from_slice(&index.to_le_bytes());
                    }
                    let bytes = Arc::<[u8]>::from(data);
                    lease.confirm_upload(bytes.len() as u64 + overhead, 0);
                    Ok(Loaded {
                        binding: None,
                        bytes,
                        lease: Arc::new(lease),
                    })
                }),
            ));
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::system::SystemState;

    #[test]
    fn binding_charge_covers_distinct_mesh_slots_members_and_layer_words() {
        let layers = RenderLayers::default();
        let multi = layers.clone().with(130);
        let base = binding_bytes(0, 0, 0, 0, &layers).unwrap();
        let actual = binding_bytes(2, 3, 7, 2, &multi).unwrap();
        let arrays = 2 * size_of::<(Entity, u64)>()
            + 3 * size_of::<usize>()
            + 7 * source_binding_bytes()
            + 2 * (size_of::<ForestCanopySource>() + size_of_val(multi.bits()));
        assert_eq!(actual - base, arrays as u64);
        assert!(actual <= binding_bytes(2, 7, 7, 4, &multi).unwrap());
        assert_eq!(binding_bytes(1, 1, usize::MAX, 1, &layers), None);
    }

    #[test]
    fn source_remap_and_shadow_exclusion_invalidate_only_the_affected_regions() {
        let mut world = World::new();
        let mut spawn = || {
            world
                .spawn(StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap())
                .id()
        };
        let a = spawn();
        let b = spawn();
        let current_a = Arc::new(AtomicBool::new(true));
        let current_b = Arc::new(AtomicBool::new(true));
        let mut bindings = SourceBindings::default();
        bindings.watch(a, &current_a);
        bindings.watch(b, &current_b);

        let mut state = SystemState::<Query<Entity, StockChanges>>::new(&mut world);
        assert_eq!(state.get(&world).unwrap().iter().count(), 2);
        let render = world.spawn_empty().id();
        world.entity_mut(a).insert(RenderEntity::from(render));
        for source in state.get(&world).unwrap().iter() {
            bindings.invalidate(source);
        }
        assert!(!current_a.load(Ordering::Relaxed));
        assert!(current_b.load(Ordering::Relaxed));

        world.entity_mut(b).insert(NoCpuCulling);
        for source in state.get(&world).unwrap().iter() {
            bindings.invalidate(source);
        }
        assert!(!current_b.load(Ordering::Relaxed));
    }
}
