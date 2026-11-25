//! Join a current canopy product to whole masked stock draws before extraction.

use super::*;
use bevy::{
    pbr::{
        ForestCanopyRoster, ForestCanopySource, ForestDirectionalCanopy,
        ForestDirectionalCanopyOffer, PreparedStandardMask,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_world::{
    WorldError,
    hlod::{HlodRequest, forest_canopy::ForestCanopyProxy},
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
        bytes: Arc<[u8]>,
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
                let image = match (
                    recipe.textures.base_color(),
                    actual.base_color_texture.as_ref(),
                ) {
                    (Some(slot), Some(image)) => {
                        match live.textures.shadow_image_bytes_current(slot, image.id()) {
                            Some(true) => {}
                            Some(false) => return Err(Rejection::TaintedImage(slot)),
                            None => return Err(Rejection::MaterialTextureChanged(material)),
                        }
                        live.textures
                            .confirmed_tail(slot)
                            .filter(|(current, _, _)| *current == image.id())
                            .map(|(image, gpu, _)| (image, gpu))
                    }
                    (Some(slot), None) if live.textures.confirmed_tail(slot).is_none() => None,
                    (None, None) => None,
                    _ => return Err(Rejection::MaterialTextureChanged(material)),
                };
                Ok(ForestCanopySource {
                    members: members.into_boxed_slice(),
                    cutoff_bits: cutoff.to_bits(),
                    image,
                    layers: layers.clone(),
                })
            })
            .collect::<Result<Box<[_]>, Rejection>>()?;
        let canopy = ForestDirectionalCanopy::new(
            sources,
            &self.stock,
            proxy.fingerprint().digest,
            bytes,
            mesh.vertices,
            mesh.indices,
            proxy.quality.min_world_units_per_texel,
            proxy.quality.light_elevation_degrees,
            self.receipt.clone(),
        )
        .ok_or(Rejection::Coverage)?;
        Ok(ForestDirectionalCanopyOffer {
            eye: view.pass.eye.into(),
            sun: view.pass.sun.into(),
            clip_from_world: view.clip_from_world,
            canopy: Arc::new(canopy),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rejection {
    RequestChanged,
    ProxyOutsideFrustum,
    StockRoster,
    SourceMeshSlot(Entity),
    TaintedMesh(usize),
    SourcePoses(Entity),
    Stock(capture::Rejection),
    SourceRecipe(AssetId<StandardMaterial>),
    SourceMaterial(AssetId<StandardMaterial>),
    MaterialRasterChanged(AssetId<StandardMaterial>),
    MaterialTextureChanged(AssetId<StandardMaterial>),
    TaintedImage(usize),
    Coverage,
}

#[derive(Default)]
pub(in crate::forest_view::runtime) struct Loader {
    generation: Option<HlodRequest>,
    worker: Option<([u8; 32], Task<Result<Loaded, WorldError>>)>,
    loaded: BTreeMap<[u8; 32], Loaded>,
    failed: BTreeSet<[u8; 32]>,
}

struct Loaded {
    bytes: Arc<[u8]>,
    _lease: Lease,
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

    pub(super) fn loaded(&self, product: &ForestCanopyProxy) -> Option<Arc<[u8]>> {
        Some(
            self.loaded
                .get(&product.fingerprint().digest)?
                .bytes
                .clone(),
        )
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
            let Some(host_peak) = bytes.checked_mul(3) else {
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
                    lease.confirm_upload(bytes.len() as u64, 0);
                    Ok(Loaded {
                        bytes,
                        _lease: lease,
                    })
                }),
            ));
            break;
        }
    }
}
