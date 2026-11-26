//! Stream authenticated shadow geometry for the physical main C3 pass.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use bevy::camera::primitives::Aabb;
use bevy::light::{
    Cascades, DirectionalLightShadowMap,
    directional_shadow_candidates::DirectionalShadowView,
    shadow_spatial::{
        DirectionalRegionalCasters, PrepareShadowCasterCuts, RegionalShadowPage,
        ShadowReceiverRegion,
    },
};
use bevy::pbr::{
    ForestDirectionalCuts, RegionalCanopyHandoff, RegionalCanopyMesh, RegionalCanopyOffer,
    RegionalCanopyReceipt, install_regional_canopy_handoff,
};
use bevy::render::{Extract, ExtractSchedule, RenderApp};
use bevy::tasks::IoTaskPool;
use mundus_world::hlod::{
    donors::DonorResolver,
    forest_canopy::{ForestCanopyCatalogue, ForestCanopyRegion},
    node_packet::codec::NodePacketSource,
    service::node_packet::NodePacketStore,
};
use mundus_world::{BaseAlpha, BaseGeometry, Bounds};

use crate::SceneIndex;
use crate::forest_discovery::dispatch::{
    DirectionalForestPass, DirectionalForestViews, DispatchForestDiscovery,
};
use crate::memory::{Account, BackingKind, Consumer, Lease, Memory};
use crate::render::gpu_frame_timing::EarlyC3;
use crate::stream::{CoverageIndex, RegionalStock};
use crate::texture::TextureStream;

use super::*;

#[derive(Resource)]
pub(crate) struct RegionalCanopies {
    account: Account,
    catalogue_task: Option<Task<Result<Option<Catalogue>, WorldError>>>,
    catalogue: Option<Catalogue>,
    catalogue_after: Instant,
    room: Option<Entity>,
    source_revision: Option<(u64, u64)>,
    tainted: BTreeSet<String>,
    entries: HashMap<usize, Entry>,
    reads: Vec<usize>,
    offers: Vec<RegionalCanopyOffer>,
    applied_view: Option<DirectionalForestPass>,
    applied: BTreeSet<HlodNode>,
    clock: u64,
    last_trace: Instant,
}

struct Catalogue {
    store: Arc<NodePacketStore>,
    products: ForestCanopyCatalogue,
    index: CoverageIndex,
    _lease: Lease,
}

enum Body {
    Reading(Task<Result<Arc<RegionalCanopyMesh>, WorldError>>),
    Ready(Arc<RegionalCanopyMesh>),
    Failed,
}

struct Entry {
    body: Body,
    receipt: Arc<RegionalCanopyReceipt>,
    used: u64,
    stock: StockRoster,
}

#[derive(Default)]
struct StockRoster {
    revision: Option<u64>,
    pages: Vec<PageStock>,
    groups: Arc<[Entity]>,
}

#[derive(Default)]
struct PageStock {
    root: Option<Entity>,
    groups: Arc<[Entity]>,
}

impl StockRoster {
    fn update(&mut self, region: &ForestCanopyRegion, stock: &RegionalStock<'_>) {
        if self.revision == Some(stock.revision()) {
            return;
        }
        self.revision = Some(stock.revision());
        let covered = region
            .cells()
            .iter()
            .filter(|cell| !cell.bases.is_empty())
            .flat_map(|cell| cell.pages.iter().map(move |page| (cell, page.id)));
        let mut changed = false;
        for (index, (cell, id)) in covered.enumerate() {
            if index == self.pages.len() {
                self.pages.push(PageStock::default());
            }
            let page = &mut self.pages[index];
            let root = stock.page(id);
            if page.root != root {
                changed = true;
                page.root = root;
                let mut groups = Vec::new();
                if root.is_some() {
                    stock.collect(
                        id,
                        |base| cell.bases.iter().any(|candidate| candidate.id == base),
                        &mut groups,
                    );
                    groups.sort_unstable();
                }
                page.groups = groups.into();
            }
        }
        if changed {
            self.groups = self
                .pages
                .iter()
                .flat_map(|page| page.groups.iter().copied())
                .collect();
        }
    }
}

#[derive(SystemParam)]
struct Sources<'w> {
    owner: Res<'w, ForestTierStartup>,
    stream: Res<'w, Stream>,
    index: Res<'w, SceneIndex>,
    geometry: Res<'w, MeshStream>,
    textures: Res<'w, TextureStream>,
    canopy: Res<'w, CanopyJobs>,
}

pub(crate) fn install(app: &mut App) {
    let configured = app
        .world()
        .get_resource::<crate::config::ExteriorView>()
        .and_then(|view| view.shadows)
        .and_then(|shadows| shadows.forest_hlod)
        .is_some();
    if !configured {
        return;
    }
    let now = Instant::now();
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Shadow, BackingKind::Dedicated);
    app.insert_resource(RegionalCanopies {
        account,
        catalogue_task: None,
        catalogue: None,
        catalogue_after: now,
        room: None,
        source_revision: None,
        tainted: BTreeSet::new(),
        entries: HashMap::new(),
        reads: Vec::new(),
        offers: Vec::new(),
        applied_view: None,
        applied: BTreeSet::new(),
        clock: 0,
        last_trace: now,
    });
    app.init_resource::<DirectionalRegionalCasters>();
    install_regional_canopy_handoff(app);
    app.add_systems(
        PostUpdate,
        select
            .in_set(PrepareShadowCasterCuts)
            .after(DispatchForestDiscovery)
            .after(crate::geometry::track_authored_mesh_changes)
            .after(crate::texture::track_authored_image_changes)
            .after(crate::stream::shadow_visibility::publish),
    );
    app.sub_app_mut(RenderApp)
        .add_systems(ExtractSchedule, extract);
}

use bevy::ecs::system::SystemParam;

fn extract(regions: Extract<Res<RegionalCanopies>>, mut cuts: ResMut<ForestDirectionalCuts>) {
    cuts.replace_regional(regions.offers.iter().cloned().collect());
}

impl RegionalCanopies {
    pub(crate) fn has_cut(&self, view: DirectionalForestPass) -> bool {
        self.applied_view == Some(view) && !self.applied.is_empty()
    }

    /// A recent regional draw makes overlapping legacy tier preparation redundant.
    /// If the next cut changes, unprepared legacy tiers still have normal stock coverage.
    pub(crate) fn covers(&self, view: DirectionalForestPass, node: HlodNode) -> bool {
        self.has_cut(view) && (self.applied.contains(&node) || has_ancestor(&self.applied, node))
    }

    fn poll_catalogue(&mut self, sources: &Sources, now: Instant) {
        if let Some(task) = &mut self.catalogue_task {
            if let Some(result) = block_on(poll_once(task)) {
                self.catalogue_task = None;
                self.catalogue_after = now + Duration::from_secs(5);
                match result {
                    Ok(catalogue) => {
                        if let Some(catalogue) = &catalogue {
                            info!(
                                regions = catalogue.products.regions().len(),
                                bytes = catalogue.products.retained_bytes(),
                                "independent forest canopy catalogue ready"
                            );
                        }
                        self.catalogue = catalogue;
                    }
                    Err(error) => debug!(%error, "independent forest canopy catalogue unavailable"),
                }
            }
        } else if self.catalogue.is_none() && now >= self.catalogue_after {
            if !self.account.allows_growth() {
                return;
            }
            let reader = sources.owner.canopy_reader();
            let job = sources.owner.job.clone();
            let pages = sources.owner.pages.clone();
            let account = self.account.clone();
            self.catalogue_task = Some(IoTaskPool::get().spawn(async move {
                let store = HlodProductService::open_node_packets_if_current(
                    &reader.output,
                    reader.target,
                    reader.grant,
                    || reader.current.load(Ordering::Acquire),
                )?;
                let (vfs, world) = pages.source();
                let resolver = DonorResolver::new(vfs, world);
                let source = NodePacketSource {
                    pages: &pages,
                    resolver: &resolver,
                    recipe: job.lower.node_packet_recipe(),
                };
                let Some(bytes) = store.canopy_catalogue_bytes()? else {
                    return Ok(None);
                };
                let peak = bytes.saturating_mul(8);
                let Some(mut lease) = account.reserve_staged(0, peak, 0) else {
                    return Ok(None);
                };
                let Some(products) = store.canopy_catalogue(source, bytes)? else {
                    return Ok(None);
                };
                let index = CoverageIndex::new(products.regions().len(), |i| {
                    products.regions()[i].source_bounds()
                });
                let retained = products
                    .retained_bytes()
                    .saturating_add(index.retained_bytes());
                if retained > peak {
                    return Err(WorldError::Invalid(
                        "regional canopy catalogue exceeded its staging reservation".into(),
                    ));
                }
                lease.confirm_upload(retained, 0);
                Ok(Some(Catalogue {
                    store: Arc::new(store),
                    products,
                    index,
                    _lease: lease,
                }))
            }));
        }
    }

    fn update_taints(&mut self, sources: &Sources) {
        let revision = (
            sources.geometry.authored_stock_revision(),
            sources.textures.authored_shadow_revision(),
        );
        if self.source_revision == Some(revision) {
            return;
        }
        self.source_revision = Some(revision);
        self.tainted.clear();
        for base in &sources.index.0.base_objects {
            let BaseGeometry::Mesh { mesh } = &base.geometry else {
                continue;
            };
            let mesh_tainted = sources
                .index
                .2
                .meshes
                .get(mesh)
                .is_some_and(|&slot| sources.geometry.shadow_mesh_bytes_tainted(slot));
            let mask_tainted = std::iter::once(0)
                .chain(base.lod_materials.keys().copied())
                .map(|level| base.material_at(level))
                .filter(|material| matches!(material.alpha, BaseAlpha::Mask { .. }))
                .filter_map(|material| material.base_color_texture)
                .filter_map(|texture| sources.index.2.textures.get(texture))
                .any(|&slot| sources.textures.shadow_tail_bytes_tainted(slot));
            if mesh_tainted || mask_tainted {
                self.tainted.insert(base.id.clone());
            }
        }
    }
}

#[derive(Default)]
struct DemandStats {
    visited: usize,
    outside_projection: usize,
    incompatible_quality: usize,
    invalid_source: usize,
    unsuitable_coverage: usize,
    covered_by_parent: usize,
    pending: usize,
    denied_host: usize,
    read_failed: usize,
    rows: u64,
    groups: usize,
    body_bytes: u64,
    ready: usize,
    drawn: usize,
}

fn select(
    mut state: ResMut<RegionalCanopies>,
    sources: Sources,
    views: Res<DirectionalForestViews>,
    recv: Option<Res<EarlyC3>>,
    transforms: Query<&GlobalTransform>,
    cascades: Query<&Cascades>,
    atlas: Res<DirectionalLightShadowMap>,
    mut early_casters: ResMut<DirectionalRegionalCasters>,
    mut handoff: ResMut<RegionalCanopyHandoff>,
) {
    let state = &mut *state;
    state.offers.clear();
    state.applied_view = None;
    state.applied.clear();
    handoff.replace(std::iter::empty());
    let now = Instant::now();
    let Some(scope) = sources
        .owner
        .request_scope(&sources.stream)
        .filter(|_| sources.canopy.enabled())
    else {
        state.room = None;
        return;
    };
    state.poll_catalogue(&sources, now);
    state.update_taints(&sources);
    let Some(catalogue) = &state.catalogue else {
        return;
    };
    if state.room != Some(scope.room) {
        state.room = Some(scope.room);
        for entry in state.entries.values_mut() {
            entry.stock = StockRoster::default();
        }
    }
    let Some(stock) = sources.stream.regional_stock(scope.room, &scope.source) else {
        return;
    };
    let Some(view) = views
        .current(&scope)
        .find(|view| view.pass.is_main() && view.pass.cascade == 3)
    else {
        return;
    };
    if !transforms
        .get(scope.room)
        .is_ok_and(|pose| pose.affine() == bevy::math::Affine3A::IDENTITY)
    {
        return;
    }
    let Ok(fits) = cascades.get(view.pass.sun) else {
        return;
    };
    if fits.is_shared(view.pass.eye, 3)
        || fits.cascades.values().any(|maps| {
            maps.get(3)
                .is_some_and(|map| map.shared_with == Some(view.pass.eye))
        })
    {
        return;
    }
    let Ok(sun) = transforms.get(view.pass.sun) else {
        return;
    };
    let elevation = f64::from(sun.back().dot(Vec3::Y).clamp(-1., 1.))
        .asin()
        .to_degrees();
    let projection = Mat4::from_cols_array(&view.clip_from_world.map(f32::from_bits)).transpose();
    let texel = [projection.x_axis, projection.y_axis]
        .map(|axis| 2. / (axis.truncate().length() * atlas.size as f32));
    let texel = f64::from(texel[0].min(texel[1]));
    if !texel.is_finite() || !elevation.is_finite() {
        return;
    }
    let region = recv
        .as_ref()
        .filter(|recv| recv.applied)
        .and_then(|recv| recv.region.as_ref())
        .filter(|(key, _)| key.camera == view.pass.eye && key.light == view.pass.sun)
        .map(|(_, region)| region.as_ref());
    let intersects = |bounds| view.intersects(bounds) && reaches_receiver(bounds, region);
    state.applied_view = Some(view.pass);

    state.clock = state.clock.wrapping_add(1);
    let clock = state.clock;
    let trace = now.duration_since(state.last_trace) >= Duration::from_secs(1);
    let mut stats = DemandStats::default();
    let products = catalogue.products.regions();
    let mut candidates = Vec::new();
    catalogue.index.visit_matching(
        intersects,
        |i| products[i].source_bounds(),
        |index| {
            let product = &products[index];
            stats.visited += 1;
            // This cascade's receiver footprint controls the approximation, even
            // when a grazing ray reaches a caster close to the eye.
            if texel < product.quality.min_world_units_per_texel
                || !(product.quality.light_elevation_degrees[0]
                    ..=product.quality.light_elevation_degrees[1])
                    .contains(&elevation)
            {
                stats.incompatible_quality += 1;
            } else if !intersects(world_bounds(product)) {
                stats.outside_projection += 1;
            } else if !state.tainted.is_empty()
                && product
                    .cells()
                    .iter()
                    .flat_map(|cell| &cell.bases)
                    .any(|base| state.tainted.contains(&base.id))
            {
                stats.invalid_source += 1;
            } else {
                let (near_rows, rows) = product
                    .cells()
                    .iter()
                    .filter(|cell| !cell.bases.is_empty())
                    .fold((0, 0), |(near, all), cell| {
                        let count = cell
                            .bases
                            .iter()
                            .map(|base| u64::from(base.rows))
                            .sum::<u64>();
                        (
                            near + if intersects(cell.bounds) { count } else { 0 },
                            all + count,
                        )
                    });
                if near_rows == 0 || near_rows.saturating_mul(4) < rows {
                    stats.unsuitable_coverage += 1;
                } else {
                    candidates.push((index, near_rows));
                }
            }
            true
        },
    );
    candidates.sort_unstable_by_key(|&(index, rows)| {
        (
            std::cmp::Reverse(products[index].node().level()),
            std::cmp::Reverse(rows),
            products[index].node(),
        )
    });

    state.reads.retain(|index| {
        let Some(entry) = state.entries.get_mut(index) else {
            return false;
        };
        let Body::Reading(task) = &mut entry.body else {
            return false;
        };
        let Some(result) = block_on(poll_once(task)) else {
            return true;
        };
        entry.body = match result {
            Ok(body) => Body::Ready(body),
            Err(error) => {
                warn!(%error, "independent forest canopy mesh rejected");
                Body::Failed
            }
        };
        false
    });

    let mut readers = state.reads.len();
    let worker_count = IoTaskPool::get().thread_num().div_ceil(2).max(1);
    let mut requested = BTreeSet::new();
    let mut covered = BTreeSet::new();
    let mut early_pages = Vec::new();
    for (index, rows) in candidates {
        let product = &products[index];
        let node = product.node();
        if has_ancestor(&covered, node) {
            stats.covered_by_parent += 1;
            continue;
        }
        if !state.entries.contains_key(&index) && !has_ancestor(&requested, node) {
            if readers < worker_count {
                if let Some(task) = prepare(&catalogue.store, product, &state.account) {
                    readers += 1;
                    state.reads.push(index);
                    state.entries.insert(
                        index,
                        Entry {
                            body: Body::Reading(task),
                            used: clock,
                            receipt: Arc::default(),
                            stock: StockRoster::default(),
                        },
                    );
                } else {
                    stats.denied_host += 1;
                }
            }
            requested.insert(node);
        }
        let Some(entry) = state.entries.get_mut(&index) else {
            stats.pending += 1;
            continue;
        };
        entry.used = clock;
        let mesh = match &entry.body {
            Body::Ready(mesh) => mesh.clone(),
            Body::Reading(_) => {
                stats.pending += 1;
                continue;
            }
            Body::Failed => {
                stats.read_failed += 1;
                continue;
            }
        };
        let Some(cell) = footprint(node) else {
            continue;
        };
        stats.body_bytes += product.mesh.body.len;
        let ready = entry.receipt.ready();
        // The render world may admit this body this frame. Keep ready descendants
        // as fallback until the regional GPU backing is actually prepared.
        entry.stock.update(product, &stock);
        let excluded = entry.stock.groups.clone();
        if ready {
            covered.insert(node);
            if entry.receipt.frame().is_some() {
                state.applied.insert(node);
            }
            stats.ready += 1;
            stats.rows += rows;
            stats.groups += excluded.len();
            if trace {
                debug!(
                    ?node,
                    reachable_rows = rows,
                    live_groups = excluded.len(),
                    proxy_indices = product.mesh.indices,
                    mesh_bytes = product.mesh.body.len,
                    "independent forest canopy region support"
                );
            }
            let fingerprint = product.fingerprint().digest;
            early_pages.extend(entry.stock.pages.iter().filter_map(|page| {
                Some(RegionalShadowPage {
                    page: page.root?,
                    region: fingerprint,
                    members: page.groups.clone(),
                })
            }));
        }
        stats.drawn += usize::from(entry.receipt.frame().is_some());
        state.offers.push(RegionalCanopyOffer {
            eye: view.pass.eye.into(),
            sun: view.pass.sun.into(),
            clip_from_world: view.clip_from_world,
            cell,
            mesh,
            excluded,
            receipt: entry.receipt.clone(),
        });
    }

    early_casters.replace(
        DirectionalShadowView {
            camera: view.pass.eye,
            light: view.pass.sun,
        },
        early_pages,
    );
    handoff.replace(state.offers.iter().cloned());
    if state.account.host_reclaim_pressure() > 0 {
        state
            .entries
            .retain(|_, entry| entry.used == clock || matches!(entry.body, Body::Failed));
    }
    if trace {
        state.last_trace = now;
        debug!(
            regions = products.len(),
            offers = state.offers.len(),
            readers,
            visited = stats.visited,
            projection = stats.outside_projection,
            quality = stats.incompatible_quality,
            source = stats.invalid_source,
            support = stats.unsuitable_coverage,
            ancestor = stats.covered_by_parent,
            pending = stats.pending,
            denied_host = stats.denied_host,
            read_failed = stats.read_failed,
            ready = stats.ready,
            previously_drawn = stats.drawn,
            reachable_rows = stats.rows,
            covered_live_groups = stats.groups,
            offered_bytes = stats.body_bytes,
            "independent forest canopy demand"
        );
    }
}

fn prepare(
    store: &Arc<NodePacketStore>,
    product: &ForestCanopyRegion,
    account: &Account,
) -> Option<Task<Result<Arc<RegionalCanopyMesh>, WorldError>>> {
    let bytes = product.mesh.body.len;
    let mut lease = account.reserve_staged(0, bytes.checked_mul(3)?, 0)?;
    let store = store.clone();
    let product = product.clone();
    Some(IoTaskPool::get().spawn(async move {
        let data = store.read_canopy_region_mesh(&product, bytes)?;
        let bytes = super::super::forest_view::canopy_world_bytes(data, &product.mesh)?;
        lease.confirm_upload(bytes.len() as u64, 0);
        RegionalCanopyMesh::new(
            product.fingerprint().digest,
            bytes,
            product.mesh.vertices,
            product.mesh.indices,
            product.quality.min_world_units_per_texel,
            product.quality.light_elevation_degrees,
        )
        .map(|mesh| Arc::new(mesh.with_owner(Arc::new(lease))))
        .ok_or_else(|| WorldError::Invalid("invalid independent forest canopy mesh".into()))
    }))
}

fn world_bounds(region: &ForestCanopyRegion) -> Bounds {
    let mesh = &region.mesh;
    Bounds {
        min: std::array::from_fn(|i| mesh.origin[i] + mesh.bounds.min[i]),
        max: std::array::from_fn(|i| mesh.origin[i] + mesh.bounds.max[i]),
    }
}

fn reaches_receiver(bounds: Bounds, region: Option<&dyn ShadowReceiverRegion>) -> bool {
    region.is_none_or(|region| {
        !region.outside(&Aabb::from_min_max(bounds.min.into(), bounds.max.into()))
    })
}

fn has_ancestor(nodes: &BTreeSet<HlodNode>, node: HlodNode) -> bool {
    std::iter::successors(node.parent(), |node| node.parent())
        .any(|ancestor| nodes.contains(&ancestor))
}

fn footprint(node: HlodNode) -> Option<[[i128; 2]; 2]> {
    let width = i128::from(node.level().width_meters());
    let [x, z] = node.xz();
    let min = [x.checked_mul(width)?, z.checked_mul(width)?];
    Some([
        min,
        [min[0].checked_add(width)?, min[1].checked_add(width)?],
    ])
}
