//! Prepare compact streams for physical local groups and observed stock shadow draws.

use std::{collections::HashMap, fs, io, path::PathBuf};

use bevy::{
    pbr::{
        CompactShadowCertificate, CompactShadowGeometry, CompactShadowKey, CompactShadowLayout,
        CompactShadowTier,
    },
    prelude::*,
    render::{Extract, ExtractSchedule, Render, RenderApp, RenderSystems, renderer::RenderDevice},
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_cook::mesh::shadow::{CompileError, ShadowCache, ShadowWork};
use mundus_vfs::Vfs;
use mundus_world::{MeshVertex, shadow_geometry::ShadowLayout};

use crate::{
    Pilot,
    geometry::{MeshStream, compact_shadow_sources::ShadowMeshTicket},
    memory::{Account, BackingKind, Consumer, Lease, Memory},
    stream::Stream,
};

#[derive(SystemSet, Clone, Debug, Eq, PartialEq, Hash)]
pub(super) struct PublishCompactShadow;

pub(crate) fn install(app: &mut App, paths: Paths) {
    app.world_mut()
        .resource_mut::<MeshStream>()
        .enable_compact_shadow_sources();
    crate::geometry::shadow::install_source_invalidation(app);
    let memory = app.world().resource::<Memory>();
    let account = memory.account(Consumer::Shadow, BackingKind::Dedicated);
    app.sub_app_mut(RenderApp)
        .insert_resource(CompactShadowGeometry::new(
            crate::memory::dedicated_render_budget(account.clone()),
        ))
        .insert_resource(Products {
            paths,
            account,
            cache: None,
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
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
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
        let private_path = root.join("shadow-geometry-v1");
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

#[derive(Resource)]
struct Products {
    paths: Paths,
    account: Account,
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
    bytes: Vec<u8>,
    _staging: Lease,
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
                masked_draws = masked.draws,
                masked_indices = masked.indices,
                backing_bytes = compact.backing_bytes(),
                "submitted compact caster geometry"
            );
        }
    }
    let current = |key: CompactShadowKey, generation| {
        meshes.compact_shadow_source_generation(key.mesh) == Some(generation)
    };
    compact.retain_current(|key, certificate| current(key, certificate.generation));
    products
        .failed
        .retain(|&key, &mut generation| current(key, generation));
    products
        .receipts
        .retain(|&key, certificate| current(key, certificate.generation));
    if let Some(built) = products
        .worker
        .as_mut()
        .and_then(|worker| block_on(poll_once(worker)))
    {
        products.worker = None;
        products.cache = built.cache;
        if current(built.key, built.generation) {
            match built.result {
                Ok(Some(product)) => products.pending = Some((built.key, product)),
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
        !current(*key, product.certificate.generation)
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
            let level = requested_level(key.tier, source_level);
            let source = asset.lods.get(source_level)?;
            let target = asset.lods.get(level)?;
            let max_bytes = u64::from(target.vertices.min(target.indices))
                * layout(key).stride() as u64
                + u64::from(target.indices) * 4;
            (max_bytes <= max_buffer_size).then_some((
                key,
                source_level != level,
                source.indices.saturating_sub(target.indices),
                target.indices,
            ))
        })
        .collect();
    // A ready alternate changes raster work. Exact layout savings come after
    // alternate tiers, ordered by their current source and replacement size.
    candidates.sort_unstable_by_key(|&(_, alternate, saved, indices)| {
        std::cmp::Reverse((alternate, saved, indices))
    });
    let Some((key, ticket, layout, work, staging)) =
        candidates.into_iter().find_map(|(key, _, _, _)| {
            let ticket = meshes.compact_shadow_ticket(key.mesh)?;
            let layout = layout(key);
            let (work, peak) = limits(&ticket, layout)?;
            let staging = products.account.reserve_staged(0, peak, 0)?;
            Some((key, ticket, layout, work, staging))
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
            if cache.is_none() {
                cache = Some(Stores::open(&paths, || ticket.current())?);
            }
            prepare(
                cache.as_mut().expect("opened caster cache"),
                &ticket,
                requested_level(key.tier, ticket.level()),
                layout,
                work,
                staging,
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

fn requested_level(tier: CompactShadowTier, source: usize) -> usize {
    match tier {
        CompactShadowTier::Exact => source,
        CompactShadowTier::Authored(level) => level,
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
    mut products: ResMut<Products>,
    mut compact: ResMut<CompactShadowGeometry>,
) {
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

fn limits(ticket: &ShadowMeshTicket, layout: ShadowLayout) -> Option<(ShadowWork, u64)> {
    let mesh = &ticket.asset;
    let source_size = mesh.byte_len()?;
    let header = 40 + 4 * u64::try_from(mesh.lods.len()).ok()?;
    let mut staged = header;
    let mut source_bytes = 0u64;
    let mut tier_peak = 0;
    for (level, tier) in mesh.lods.iter().enumerate() {
        let range = mesh.range(level)?;
        let read = Vfs::range_read_bound(range, source_size)?;
        let vertices = u64::from(tier.vertices);
        let indices = u64::from(tier.indices) * 4;
        let output = vertices
            .checked_mul(layout.stride() as u64)?
            .checked_add(indices)?;
        staged = staged.checked_add(output)?;
        source_bytes = source_bytes.checked_add(read)?;
        // Typed source geometry, the remap table and growing output Vec can
        // coexist. Budget a full hash-table growth and packed verification.
        let remap_slot = size_of::<([u32; 5], u32)>() as u64 + 1;
        let temporary = read
            .checked_mul(2)?
            .checked_add(vertices.checked_mul(size_of::<MeshVertex>() as u64 + remap_slot * 4)?)?
            .checked_add(output.checked_mul(2)?)?
            .checked_add(indices)?;
        tier_peak = tier_peak.max(temporary);
    }
    let work = ShadowWork {
        source_bytes,
        product_header_bytes: Vfs::range_read_bound(0..header, staged)?,
        staged_bytes: staged.checked_add(64)?,
        publish_bytes: 0,
    };
    Some((work, ticket.capture_bytes().checked_add(tier_peak)?))
}

fn prepare(
    stores: &mut Stores,
    ticket: &ShadowMeshTicket,
    level: usize,
    layout: ShadowLayout,
    mut work: ShadowWork,
    staging: Lease,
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
    let Some(tier) = product.tiers().get(level) else {
        return Ok(None);
    };
    let certificate = CompactShadowCertificate {
        generation: ticket.generation(),
        product: product.fingerprint().digest,
        tier: level,
        vertices: tier.vertices,
        indices: tier.indices,
    };
    let bytes = product.read_tier(
        level,
        product.read_bound(level).expect("validated compact tier"),
    )?;
    debug!(
        recipe = product.key(),
        level,
        reused,
        bytes = bytes.len(),
        "prepared compact caster geometry"
    );
    Ok(ticket.current().then_some(Product {
        certificate,
        bytes,
        _staging: staging,
    }))
}
