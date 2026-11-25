//! Join a current canopy product to whole masked stock draws before extraction.

use super::*;
use bevy::{
    pbr::{
        ForestCanopyMaskBinding, ForestCanopyRoster, ForestCanopySource, ForestDirectionalCanopy,
        ForestDirectionalCanopyOffer, PreparedStandardMask,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_world::{
    WorldError,
    hlod::{HlodRequest, forest_canopy::ForestCanopyProxy},
};
use std::{mem::size_of_val, sync::Weak};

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
        let eligible = |node: HlodNode, bounds: Bounds, retained: bool| {
            view.intersects(bounds)
                && HlodDistance::to_bounds(view.position, bounds)
                    .is_ok_and(|distance| bands.band(node.level()).wants_proxy(distance, retained))
        };
        for (&node, tier) in input.tiers.plans {
            if self.plans.contains_key(&node) {
                continue;
            }
            let Some(bounds) = tier.bounds() else {
                continue;
            };
            if !eligible(node, bounds, false) {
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
        offered.extend(self.plans.iter().filter_map(|(&node, plan)| {
            let retained = plan.receipt.frame().is_some();
            eligible(node, plan.bounds, retained).then(|| plan.clone())
        }));
        offered.sort_unstable_by_key(|plan| {
            let node = plan.product.node();
            (std::cmp::Reverse(node.level()), node)
        });
    }

    pub(super) fn current(&self, pass: DirectionalForestPass) -> impl Iterator<Item = &Arc<Plan>> {
        self.views.get(&pass).into_iter().flatten()
    }
}

pub(super) struct Plan {
    pub(super) product: Arc<ForestCanopyProxy>,
    bounds: Bounds,
    source: SourceRoster,
    materials: BTreeMap<AssetId<StandardMaterial>, Material>,
    stock: ForestCanopyRoster,
    pub(super) selected: BTreeSet<Entity>,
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
        let (stock, materials) = source.canopy_stock(&logical)?;
        let mut by_material = BTreeMap::new();
        for (&asset, recipe) in materials.iter().zip(recipes) {
            if by_material
                .insert(asset, recipe)
                .is_some_and(|old| old != recipe)
            {
                return None;
            }
        }
        let selected = stock.draws().map(|draw| draw.id()).collect();
        let logical: Vec<_> = materials.into_iter().zip(logical).collect();
        let stock = ForestCanopyRoster::new(stock, &logical)?;
        Some(Self {
            product,
            bounds: tier.bounds()?,
            source,
            materials: by_material,
            selected,
            stock,
            receipt: Arc::default(),
        })
    }

    pub(super) fn offer(
        &self,
        view: DirectionalForestView,
        live: &capture::Live,
        layers: &RenderLayers,
        payload: &mut Loaded,
        memory: &Memory,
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
        if !view.intersects(bounds) {
            return Err(Rejection::ProxyOutsideFrustum);
        }
        // The prior render offer remains alive until this extraction publishes its cuts.
        // Dropping the last offer releases all members, including their weak pose references.
        let canopy = match payload.binding.upgrade() {
            Some(binding) if binding.current(self, live, layers)? => binding,
            _ => {
                let binding = Arc::new(self.capture(live, layers, payload, memory)?);
                payload.binding = Arc::downgrade(&binding);
                binding
            }
        };
        Ok(ForestDirectionalCanopyOffer {
            eye: view.pass.eye.into(),
            sun: view.pass.sun.into(),
            clip_from_world: view.clip_from_world,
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
        let retained_bytes = |slots, cohorts| {
            binding_bytes(pages.len(), slots, self.selected.len(), cohorts, layers)
                .ok_or(Rejection::SourceMemory)
        };
        // At most one mesh slot per member and one cohort per authored material.
        let upper = retained_bytes(self.selected.len(), self.materials.len())?;
        let mut lease = memory
            .account(Consumer::Shadow, BackingKind::Dedicated)
            .reserve_staged(0, upper, 0)
            .ok_or(Rejection::SourceMemory)?;
        let mut mesh_slots = Vec::new();
        let mut by_material = BTreeMap::<_, Vec<_>>::new();
        let draws = self
            .source
            .source_inputs_for_stock(live.stream, live.request, &self.selected)
            .ok_or(Rejection::StockRoster)?;
        for draw in draws {
            let slot = draw
                .mesh_slot
                .ok_or(Rejection::SourceMeshSlot(draw.entity))?;
            if live.geometry.shadow_mesh_bytes_tainted(slot) {
                return Err(Rejection::TaintedMesh(slot));
            }
            mesh_slots.push(slot);
            let poses = draw.poses.ok_or(Rejection::SourcePoses(draw.entity))?;
            let source = OpaqueShadowSource {
                // An unresolved source still owns its authenticated authored rows.
                // A visible group must also resolve its actual render model and mesh.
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
                let (cutoff_bits, mask_binding) = self.mask_binding(material, live)?;
                Ok(ForestCanopySource {
                    members: members.into_boxed_slice(),
                    cutoff_bits,
                    mask_binding,
                    layers: layers.clone(),
                })
            })
            .collect::<Result<Box<[_]>, Rejection>>()?;
        let proxy = &self.product;
        let mesh = &proxy.mesh;
        let cohort_count = sources.len();
        let canopy = ForestDirectionalCanopy::new(
            sources,
            &self.stock,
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
        let retained = retained_bytes(mesh_slots.len(), cohort_count)?;
        lease.confirm_upload(retained, 0);
        debug!(
            node = ?proxy.node(),
            sources = self.selected.len(),
            pages = pages.len(),
            mesh_slots = mesh_slots.len(),
            retained_bytes = retained,
            "captured regional canopy source bindings"
        );
        Ok(Binding {
            canopy,
            pages,
            mesh_slots,
            _sources: lease,
            _body: payload.lease.clone(),
        })
    }

    fn mask_binding(
        &self,
        material: AssetId<StandardMaterial>,
        live: &capture::Live,
    ) -> Result<(u32, ForestCanopyMaskBinding), Rejection> {
        let recipe = *self
            .materials
            .get(&material)
            .ok_or(Rejection::SourceRecipe(material))?;
        let mundus_world::BaseAlpha::Mask { cutoff } = recipe.alpha else {
            return Err(Rejection::SourceRecipe(material));
        };
        let actual = live
            .materials
            .get(material)
            .ok_or(Rejection::SourceMaterial(material))?;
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
                    crate::texture::ShadowMaskBindingError::Tainted => {
                        Rejection::TaintedImage(slot)
                    }
                    crate::texture::ShadowMaskBindingError::UntrustedPlaceholder => {
                        Rejection::UntrustedPlaceholder
                    }
                })?,
            (None, None) => ForestCanopyMaskBinding::Pending,
            _ => return Err(Rejection::MaterialTextureChanged(material)),
        };
        Ok((cutoff.to_bits(), binding))
    }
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
        size_of::<ForestShadowMember>().checked_mul(members)?,
        cohort_size.checked_mul(cohorts)?,
    ]
    .into_iter()
    .try_fold(0usize, usize::checked_add)?;
    u64::try_from(bytes).ok()
}

const ARC_COUNTS: usize = 2 * size_of::<usize>();

struct Binding {
    canopy: ForestDirectionalCanopy,
    pages: Box<[(Entity, u64)]>,
    mesh_slots: Box<[usize]>,
    _sources: Lease,
    _body: Arc<Lease>,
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
        if !Arc::ptr_eq(&plan.receipt, &self.canopy.receipt)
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
                || (cohort.cutoff_bits, cohort.mask_binding) != plan.mask_binding(material, live)?
                || !render_entities_current(&cohort.members, live.stock, layers)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn render_entities_current(
    members: &[ForestShadowMember],
    stock: &Stock,
    layers: &RenderLayers,
) -> Result<bool, Rejection> {
    for member in members {
        let main = member.main.id();
        let poses = member.poses.as_ref().ok_or(Rejection::SourcePoses(main))?;
        let render =
            capture::stock_render_with_layers(stock, main, poses, member.source, Some(layers))
                .map_err(Rejection::Stock)?;
        if render != member.render {
            return Ok(false);
        }
    }
    Ok(true)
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
    SourceRecipe(AssetId<StandardMaterial>),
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
    binding: Weak<Binding>,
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
            // The weak cache can retain one Arc allocation after its members are dropped.
            // The body lease outlives eviction while the renderer still holds an offer.
            let overhead = (size_of::<Binding>() + size_of::<Lease>() + 2 * ARC_COUNTS) as u64;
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
                        binding: Weak::new(),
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
            + 7 * size_of::<ForestShadowMember>()
            + 2 * (size_of::<ForestCanopySource>() + size_of_val(multi.bits()));
        assert_eq!(actual - base, arrays as u64);
        assert!(actual <= binding_bytes(2, 7, 7, 4, &multi).unwrap());
        assert_eq!(binding_bytes(1, 1, usize::MAX, 1, &layers), None);
    }

    #[test]
    fn retained_canopy_observes_stock_remaps_and_raster_overrides() {
        let mut world = World::new();
        let mesh = Mesh3d::default();
        let material = MeshMaterial3d::<StandardMaterial>::default();
        let source = OpaqueShadowSource {
            mesh: mesh.id(),
            material: material.id(),
            members: 1,
        };
        let mut members = Vec::new();
        for _ in 0..2 {
            let rows = StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap();
            let poses = rows.pose_lifetime();
            let main = world
                .spawn((
                    mesh.clone(),
                    material.clone(),
                    rows,
                    GlobalTransform::IDENTITY,
                    InheritedVisibility::VISIBLE,
                ))
                .id();
            members.push(ForestShadowMember {
                main: main.into(),
                render: Entity::PLACEHOLDER,
                source,
                poses: Some(poses),
            });
        }
        let main = members[1].main.id();
        let render = world.spawn_empty().id();
        let mut state = SystemState::<Stock>::new(&mut world);
        let mut check = |world: &mut World, members: &[ForestShadowMember]| {
            render_entities_current(
                members,
                &state.get(world).unwrap(),
                &RenderLayers::default(),
            )
        };
        assert_eq!(check(&mut world, &members), Ok(true));
        world.entity_mut(main).insert(RenderEntity::from(render));
        assert_eq!(check(&mut world, &members), Ok(false));
        members[1].render = render;
        assert_eq!(check(&mut world, &members), Ok(true));
        world.entity_mut(main).insert(RenderLayers::layer(1));
        assert_eq!(
            check(&mut world, &members),
            Err(Rejection::Stock(capture::Rejection::StockLayersChanged(
                main
            )))
        );
        world
            .entity_mut(main)
            .remove::<RenderLayers>()
            .insert(NotShadowCaster);
        assert_eq!(
            check(&mut world, &members),
            Err(Rejection::Stock(capture::Rejection::StockQuery(main)))
        );
    }
}
