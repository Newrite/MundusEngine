//! Prepare compact streams for physical local groups and observed stock shadow draws.

use std::{collections::HashMap, fs, io, path::PathBuf};

use bevy::{
    pbr::{
        CompactShadowCertificate, CompactShadowGeometry, CompactShadowKey, CompactShadowLayout,
        CompactShadowProductTier, CompactShadowTier, GeneratedCasterTier, LightEntity, ShadowView,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        occlusion_culling::OcclusionCulling,
        renderer::RenderDevice,
        view::{ExtractedView, NoIndirectDrawing},
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_cook::mesh::shadow::{
    self, CompileError, SHADOW_CACHE_DIRECTORY, ShadowBuild, ShadowCache, ShadowWork,
};
use mundus_vfs::Vfs;
use mundus_world::{
    NativeWorld,
    hlod::donors::geometry::GroupPlacementBases,
    shadow_geometry::{ShadowLayout, ShadowProduct},
};

use crate::{
    Pilot,
    geometry::{MeshStream, compact_shadow_sources::ShadowMeshTicket},
    memory::{Account, BackingKind, Consumer, Lease, Memory},
    stream::Stream,
};

#[derive(SystemSet, Clone, Debug, Eq, PartialEq, Hash)]
pub(super) struct PublishCompactShadow;

pub(crate) fn install(
    app: &mut App,
    paths: Paths,
    directional_error_texels: f32,
    prepared_forest: Option<PreparedForestCasters>,
    registered_casters: Option<PreparedRegisteredCasters>,
) {
    {
        let mut meshes = app.world_mut().resource_mut::<MeshStream>();
        meshes.enable_compact_shadow_sources();
        meshes.install_shadow_materials();
    }
    crate::geometry::shadow::install_source_invalidation(app);
    let memory = app.world().resource::<Memory>();
    let account = memory.account(Consumer::Shadow, BackingKind::Dedicated);
    let (prepared_forest, cache) = prepared_forest
        .map(|prepared| (Some(prepared.recipes), Some(prepared.stores)))
        .unwrap_or_default();
    app.sub_app_mut(RenderApp)
        .insert_resource(CompactShadowGeometry::new(
            crate::memory::dedicated_render_budget(account.clone()),
        ))
        .insert_resource(Products {
            paths,
            account,
            prepared_forest,
            registered_casters,
            directional_error_texels: f64::from(directional_error_texels),
            cache,
            worker: None,
            pending: None,
            failed: HashMap::new(),
            receipts: HashMap::new(),
        })
        .add_systems(ExtractSchedule, request)
        .add_systems(
            Render,
            publish
                .in_set(PublishCompactShadow)
                .in_set(RenderSystems::PrepareViews),
        );
}

#[derive(Clone)]
pub(crate) struct Paths {
    pub(crate) authored: Vec<PathBuf>,
    pub(crate) prewarmed: Vec<PathBuf>,
    pub(crate) private_root: Option<PathBuf>,
}

struct Stores {
    private: ShadowCache,
    private_path: PathBuf,
    prewarmed: Vec<ShadowCache>,
}

impl Stores {
    fn open(paths: &Paths, current: impl Fn() -> bool) -> Result<Self, CompileError> {
        let authored: Vec<_> = paths.authored.iter().map(PathBuf::as_path).collect();
        let root = paths.private_root.clone().map_or_else(
            || crate::placement_startup::native_cache_root(&authored),
            Ok,
        )?;
        let private_path = root.join(SHADOW_CACHE_DIRECTORY);
        let private = ShadowCache::open(&private_path, authored.iter().copied(), &current)?;
        let prewarmed = paths
            .prewarmed
            .iter()
            .filter_map(|base| {
                let path = ShadowCache::beside(base).ok()?;
                path.is_dir()
                    .then(|| ShadowCache::open(&path, authored.iter().copied(), &current).ok())
                    .flatten()
            })
            .collect();
        Ok(Self {
            private,
            private_path,
            prewarmed,
        })
    }
}

pub(crate) struct PreparedForestCasters {
    recipes: shadow::PreparedForestCasters,
    stores: Stores,
}

impl PreparedForestCasters {
    pub(crate) fn stats(&self) -> &ShadowBuild {
        self.recipes.stats()
    }
}

pub(crate) fn prewarm_forest(
    paths: &Paths,
    source: &Vfs,
    world: &NativeWorld,
    bases: &GroupPlacementBases,
    host_grant: u64,
    current: impl Fn() -> bool,
) -> Result<PreparedForestCasters, CompileError> {
    let mut stores = Stores::open(paths, &current)?;
    let recipes = shadow::prewarm_forest(
        source,
        world,
        bases,
        &mut stores.private,
        &stores.prewarmed,
        host_grant,
        current,
    )?;
    Ok(PreparedForestCasters { recipes, stores })
}

pub(crate) type PreparedRegisteredCasters = shadow::PreparedRegisteredCasters;

pub(crate) fn prewarm_registered(
    paths: &Paths,
    source: &Vfs,
    world: &NativeWorld,
    host_grant: u64,
    current: impl Fn() -> bool,
) -> Result<Option<PreparedRegisteredCasters>, CompileError> {
    let registered =
        |mesh: &mundus_world::MeshAsset| mesh.key.starts_with(mundus_cook::resources::MESH_PREFIX);
    if world.meshes().iter().all(|mesh| !registered(mesh)) {
        return Ok(None);
    }
    let mut stores = Stores::open(paths, &current)?;
    let prepared = shadow::prewarm_registered(
        source,
        world,
        &mut stores.private,
        &stores.prewarmed,
        host_grant,
        current,
        registered,
    )?;
    eprintln!(
        "mundus_startup event=compact_registered_casters stats={:?}",
        prepared.stats()
    );
    Ok(Some(prepared))
}

#[derive(Resource)]
struct Products {
    paths: Paths,
    account: Account,
    prepared_forest: Option<shadow::PreparedForestCasters>,
    registered_casters: Option<PreparedRegisteredCasters>,
    directional_error_texels: f64,
    cache: Option<Stores>,
    worker: Option<Task<Built>>,
    pending: Option<(CompactShadowKey, Product)>,
    failed: HashMap<CompactShadowKey, u64>,
    receipts: HashMap<CompactShadowKey, CompactShadowCertificate>,
}

struct Built {
    key: CompactShadowKey,
    generation: u64,
    cache: Option<Stores>,
    result: Result<Option<Product>, CompileError>,
}

struct Product {
    certificate: CompactShadowCertificate,
    generated: Option<GeneratedCasterTier>,
    bytes: Vec<u8>,
    _staging: Lease,
}

enum Admission {
    Registered,
    Existing { reused: bool, sealed_forest: bool },
}

fn request(
    stream: Extract<Res<Stream>>,
    pilot: Extract<Res<Pilot>>,
    meshes: Extract<Res<MeshStream>>,
    device: Res<RenderDevice>,
    mut products: ResMut<Products>,
    mut compact: ResMut<CompactShadowGeometry>,
) {
    if bevy::log::tracing::enabled!(bevy::log::Level::DEBUG) {
        let opaque = compact.stats(CompactShadowLayout::Position);
        let masked = compact.stats(CompactShadowLayout::PositionUv);
        if opaque.draws + masked.draws > 0 {
            debug!(
                opaque_draws = opaque.draws,
                opaque_indices = opaque.indices,
                opaque_alternate_draws = opaque.opaque_alternate_draws,
                generated_draws = opaque.generated_draws,
                generated_indices = opaque.generated_indices,
                masked_draws = masked.draws,
                masked_indices = masked.indices,
                backing_bytes = compact.backing_bytes(),
                "submitted compact caster geometry"
            );
        }
    }
    let current =
        |mesh, generation| meshes.compact_shadow_source_generation(mesh) == Some(generation);
    compact.retain_current(current);
    products
        .failed
        .retain(|key, generation| current(key.mesh, *generation));
    products
        .receipts
        .retain(|key, certificate| current(key.mesh, certificate.generation));
    if let Some(built) = products
        .worker
        .as_mut()
        .and_then(|worker| block_on(poll_once(worker)))
    {
        products.worker = None;
        products.cache = built.cache;
        if current(built.key.mesh, built.generation) {
            match built.result {
                Ok(Some(product)) => {
                    if let Some(tier) = product.generated {
                        compact.record_generated_tier(built.key.mesh, tier);
                    }
                    products.pending = Some((built.key, product));
                }
                Ok(None) => {
                    products.failed.insert(built.key, built.generation);
                }
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::WouldBlock) =>
                {
                    products.cache = None;
                }
                Err(error) => {
                    warn!(key = ?built.key, %error, "compact caster preparation deferred to stock geometry");
                    products.failed.insert(built.key, built.generation);
                }
            }
        }
    }
    if products.pending.as_ref().is_some_and(|(key, product)| {
        !current(key.mesh, product.certificate.generation)
            || !compact.demanded().any(|demand| demand == *key)
    }) {
        products.pending = None;
    }
    if products.worker.is_some()
        || products.pending.is_some()
        || compact.demanded().next().is_none()
        || !stream.ready(&pilot.space)
        || products.account.pressure() > 0
    {
        return;
    }
    let max_buffer_size = device.limits().max_buffer_size;
    let mut candidates: Vec<_> = compact
        .demanded()
        .filter(|key| {
            !products.failed.contains_key(key)
                && products
                    .receipts
                    .get(key)
                    .is_none_or(|receipt| !compact.resident(*key, *receipt))
        })
        .filter_map(|key| {
            let (asset, source_level) = meshes.caster_asset(key.mesh)?;
            let source = asset.lods.get(source_level)?;
            let layout = layout(key);
            let alternate = key.tier != CompactShadowTier::Exact;
            let discovers_far_caster = !alternate
                && asset.lods.len() > 1
                && layout.generated_source(asset, true) == Some(source_level)
                && compact.generated_tier(key.mesh).is_none()
                && meshes.is_far_vegetation_caster(key.mesh);
            let (vertices, indices) = match requested_tier(key.tier, source_level) {
                CompactShadowProductTier::Authored(level) => {
                    let tier = asset.lods.get(level)?;
                    (tier.vertices, tier.indices)
                }
                CompactShadowProductTier::Generated => {
                    let tier = compact.generated_tier(key.mesh)?;
                    (tier.vertices, tier.indices)
                }
            };
            let max_bytes =
                u64::from(vertices.min(indices)) * layout.stride() as u64 + u64::from(indices) * 4;
            (max_bytes <= max_buffer_size).then_some((
                key,
                alternate,
                discovers_far_caster,
                source.indices.saturating_sub(indices),
                indices,
                max_bytes,
            ))
        })
        .collect();
    // The first exact read discovers its generated tier. Protect that read for
    // demanded forest sources or unrelated large exact meshes can delay it.
    candidates.sort_unstable_by_key(|&(_, alternate, discovers_far_caster, saved, indices, _)| {
        std::cmp::Reverse((alternate, discovers_far_caster, saved, indices))
    });
    let Some((key, ticket, layout, work, staging, may_generate, registered)) = candidates
        .into_iter()
        .find_map(|(key, _, _, _, _, max_bytes)| {
            let ticket = meshes.compact_shadow_ticket(key.mesh)?;
            let layout = layout(key);
            let registered = products
                .registered_casters
                .as_ref()
                .and_then(|accepted| accepted.product(&ticket.asset, layout));
            if registered.is_none()
                && ticket
                    .asset
                    .key
                    .starts_with(mundus_cook::resources::MESH_PREFIX)
            {
                // This layout was not admitted for the current model. Stock
                // remains available, including after a live material edit.
                return None;
            }
            let work = ShadowWork::for_asset(&ticket.asset, layout, ticket.far_vegetation)?;
            let may_generate = products
                .prepared_forest
                .as_ref()
                .is_none_or(|prepared| !prepared.contains(&ticket.asset.id, layout));
            // A sealed recipe only reads its header and the selected tier.
            // The header range bound also covers one integrity-block scratch.
            let capture_bytes = registered
                .as_ref()
                .map_or_else(|| ticket.capture_bytes(), |_| 0);
            let scratch = if registered.is_none() && may_generate {
                work.working_bytes
            } else {
                max_bytes.checked_add(work.product_header_bytes)?
            };
            let peak = capture_bytes.checked_add(scratch)?;
            let staging = products.account.reserve_staged(0, peak, 0)?;
            Some((key, ticket, layout, work, staging, may_generate, registered))
        })
    else {
        return;
    };
    let cache = products.cache.take();
    let paths = products.paths.clone();
    products.worker = Some(IoTaskPool::get().spawn(async move {
        let generation = ticket.generation();
        let mut cache = cache;
        let result = (|| {
            let tier = requested_tier(key.tier, ticket.level());
            if let Some(product) = registered.as_deref() {
                return acquire(
                    product,
                    &ticket,
                    tier,
                    layout,
                    staging,
                    Admission::Registered,
                );
            }
            if cache.is_none() {
                cache = Some(Stores::open(&paths, || ticket.current())?);
            }
            prepare(
                cache.as_mut().expect("opened caster cache"),
                &ticket,
                tier,
                layout,
                work,
                staging,
                may_generate,
            )
        })();
        Built {
            key,
            generation,
            cache,
            result,
        }
    }));
}

fn requested_tier(tier: CompactShadowTier, source: usize) -> CompactShadowProductTier {
    match tier {
        CompactShadowTier::Exact => CompactShadowProductTier::Authored(source),
        CompactShadowTier::Authored(level) => CompactShadowProductTier::Authored(level),
        CompactShadowTier::Generated => CompactShadowProductTier::Generated,
    }
}

fn layout(key: CompactShadowKey) -> ShadowLayout {
    match key.layout {
        CompactShadowLayout::Position => ShadowLayout::Position,
        CompactShadowLayout::PositionUv => ShadowLayout::PositionUv,
    }
}

fn publish(
    device: Res<RenderDevice>,
    directional: Query<
        (Entity, &ExtractedView, &LightEntity),
        (
            With<ShadowView>,
            With<NoIndirectDrawing>,
            Without<OcclusionCulling>,
        ),
    >,
    mut products: ResMut<Products>,
    mut compact: ResMut<CompactShadowGeometry>,
) {
    compact.directional_errors(directional.iter().filter_map(|(entity, view, light)| {
        let LightEntity::Directional { cascade_index, .. } = light else {
            return None;
        };
        let pitch = super::directional_texel_size(&view.clip_from_view, view.viewport)?;
        let error = pitch * products.directional_error_texels;
        (error.is_finite() && error > 0.).then_some((entity, error, *cascade_index >= 3))
    }));
    let Some((key, product)) = &products.pending else {
        return;
    };
    let shared = compact.share(*key, product.certificate);
    // A current alias needs no extra backing. Under pressure, defer a new
    // allocation and let physical demand offer the durable product again.
    if !shared && products.account.pressure() > 0 {
        products.pending = None;
        return;
    }
    if shared || compact.upload(*key, product.certificate, &product.bytes, &device) {
        let (key, product) = products.pending.take().expect("uploaded caster product");
        products.receipts.insert(key, product.certificate);
        debug!(
            ?key,
            upload_bytes = if shared { 0 } else { product.bytes.len() },
            shared,
            "compact caster geometry bound"
        );
    }
}

fn prepare(
    stores: &mut Stores,
    ticket: &ShadowMeshTicket,
    tier: CompactShadowProductTier,
    layout: ShadowLayout,
    mut work: ShadowWork,
    staging: Lease,
    may_generate: bool,
) -> Result<Option<Product>, CompileError> {
    let Some(source) = ticket.capture()? else {
        return Ok(None);
    };
    let mut product = stores
        .private
        .lookup_asset(&source, layout, work.product_header_bytes)?;
    if product.is_none() {
        for store in &stores.prewarmed {
            if let Some(found) = store.lookup_asset(&source, layout, work.product_header_bytes)? {
                product = Some(found);
                break;
            }
        }
    }
    let reused = product.is_some();
    if !reused {
        if !may_generate {
            return Err("sealed forest caster product disappeared during acquisition".into());
        }
        let catalog_bytes = match fs::metadata(stores.private_path.join("active.idx")) {
            Ok(meta) => meta.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        work.publish_bytes = catalog_bytes
            .saturating_add(work.staged_bytes.saturating_mul(2))
            .saturating_add(2048);
        stores
            .private
            .reconcile_asset(&source, layout, work, || ticket.current())?;
        product = stores
            .private
            .lookup_asset(&source, layout, work.product_header_bytes)?;
    }
    let Some(product) = product.filter(|_| ticket.current()) else {
        return Ok(None);
    };
    acquire(
        &product,
        ticket,
        tier,
        layout,
        staging,
        Admission::Existing {
            reused,
            sealed_forest: !may_generate,
        },
    )
}

fn acquire(
    product: &ShadowProduct,
    ticket: &ShadowMeshTicket,
    tier: CompactShadowProductTier,
    layout: ShadowLayout,
    staging: Lease,
    admission: Admission,
) -> Result<Option<Product>, CompileError> {
    if !ticket.current() {
        return Ok(None);
    }
    let generation = ticket.generation();
    let fingerprint = product.fingerprint().digest;
    let generated = product
        .generated_tier()
        .filter(|_| {
            layout.generated_source(&ticket.asset, ticket.far_vegetation) == Some(ticket.level())
        })
        .map(|tier| GeneratedCasterTier {
            generation,
            product: fingerprint,
            vertices: tier.vertices,
            indices: tier.indices,
            surface_error: tier.surface_error,
            far_only: ticket.asset.lods.len() > 1,
        });
    let (vertices, indices, bytes, payload_bytes_read) = match tier {
        CompactShadowProductTier::Authored(level) => {
            let Some(exact) = product.tiers().get(level) else {
                return Ok(None);
            };
            let bound = product.read_bound(level).expect("validated compact tier");
            (
                exact.vertices,
                exact.indices,
                product.read_tier(level, bound)?,
                bound,
            )
        }
        CompactShadowProductTier::Generated => {
            let Some(generated) = generated else {
                return Ok(None);
            };
            let bound = product
                .generated_read_bound()
                .expect("validated generated caster tier");
            (
                generated.vertices,
                generated.indices,
                product.read_generated(bound)?,
                bound,
            )
        }
    };
    let certificate = CompactShadowCertificate {
        generation,
        product: fingerprint,
        tier,
        vertices,
        indices,
    };
    let (reused, sealed_forest, sealed_registered) = match admission {
        Admission::Registered => (true, false, true),
        Admission::Existing {
            reused,
            sealed_forest,
        } => (reused, sealed_forest, false),
    };
    debug!(
        recipe = product.key(),
        mesh = %ticket.asset.id,
        ?layout,
        ?tier,
        reused,
        sealed_forest,
        sealed_registered,
        payload_bytes_read,
        bytes = bytes.len(),
        "prepared compact caster geometry"
    );
    Ok(ticket.current().then_some(Product {
        certificate,
        generated,
        bytes,
        _staging: staging,
    }))
}
