//! Prepared upper-tier bindings over the authenticated 256 m slab roster.

pub(super) mod models;
mod source;
mod transaction;

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::{Arc, Weak};

use bevy::{
    camera::{
        RenderTarget,
        primitives::{Aabb, Frustum},
        visibility::VisibilitySystems,
    },
    core_pipeline::prepass::DeferredPrepass,
    prelude::*,
    render::view::NoIndirectDrawing,
    window::WindowRef,
};
use mundus_vfs::ResourceFingerprint;
use mundus_world::{
    BaseAlpha, Bounds, PlacementPages, Pose,
    hlod::{
        HlodLevel, HlodNode,
        forest_geometry::ForestGeometryVariant,
        node_packet::{
            NodePacket, NodePacketBucket,
            tier::{NodeTierBinding, NodeTierPayload, NodeTierPlan, NodeTierRun, NodeTierSlab},
        },
        selection::HlodDistance,
    },
};

use crate::{
    Pilot, SceneIndex,
    forest_spatial::{
        ForestBoundsVisibility, ForestSpatialPrefetch, ForestSpatialTiers, ForestTierScope,
    },
    forest_tier_startup::{CurrentForestTiers, ForestTierStartup},
    geometry::{MeshStream, forest::ForestMeshKey},
    render::MainEye,
    stream::{Stream, material_textures::MaterialTextures},
};

pub(super) struct Layout {
    pub(super) node: HlodNode,
    pub(super) bounds: Option<Bounds>,
    slabs: Vec<Arc<NodeTierSlab>>,
    pub(super) draws: BTreeMap<NodeTierBinding, Draw>,
}

pub(super) struct Draw {
    pub(super) mesh: BindingMesh,
    pub(super) material: Material,
    pub(super) bounds: Bounds,
    rows: u32,
    runs: BTreeMap<(usize, usize), Run>,
}

#[derive(Clone, PartialEq)]
pub(super) enum BindingMesh {
    Far(ForestMeshKey),
    Lower { asset: Arc<str>, level: usize },
}

impl BindingMesh {
    fn lower(bucket: &NodePacketBucket) -> Self {
        Self::Lower {
            asset: Arc::from(bucket.mesh.id.as_str()),
            level: bucket.mesh_lod,
        }
    }

    pub(super) fn far_key(&self) -> Option<ForestMeshKey> {
        match self {
            Self::Far(key) => Some(*key),
            Self::Lower { .. } => None,
        }
    }

    pub(super) fn confirmed<'a>(&self, geometry: &'a MeshStream) -> Option<&'a Handle<Mesh>> {
        match self {
            Self::Far(key) => geometry.confirmed_forest_geometry(*key),
            Self::Lower { asset, level } => geometry.confirmed_asset(asset, *level),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Material {
    pub(super) color: [f32; 3],
    pub(super) alpha: BaseAlpha,
    pub(super) textures: MaterialTextures,
}

struct Run {
    slab: usize,
    rows: Range<usize>,
    binding_rows: Range<u32>,
    bounds: Bounds,
}

impl Run {
    fn poses<'a>(&self, slabs: &'a [Arc<NodeTierSlab>]) -> &'a [Pose] {
        &slabs[self.slab].packet().poses()[self.rows.clone()]
    }
}

impl Layout {
    /// Diagnostic identity of the members and of the ordered physical source runs.
    pub(super) fn cohort_fingerprints(&self, draw: &Draw) -> (blake3::Hash, blake3::Hash) {
        let mut members = Vec::with_capacity(draw.rows as usize);
        let mut layout = blake3::Hasher::new();
        for run in draw.runs.values() {
            let slab = &self.slabs[run.slab];
            let receipt = slab.receipt();
            for axis in receipt.cell {
                layout.update(&axis.to_le_bytes());
            }
            layout.update(&receipt.layout.digest);
            layout.update(&(run.rows.start as u64).to_le_bytes());
            layout.update(&(run.rows.end as u64).to_le_bytes());
            members.extend(
                slab.packet().members()[run.rows.clone()]
                    .iter()
                    .map(|member| member.id.as_str()),
            );
        }
        members.sort_unstable();
        let mut membership = blake3::Hasher::new();
        for member in members {
            membership.update(&(member.len() as u64).to_le_bytes());
            membership.update(member.as_bytes());
        }
        (membership.finalize(), layout.finalize())
    }

    pub(super) fn slab_receipts(
        &self,
    ) -> impl Iterator<Item = &mundus_world::hlod::node_packet::tier::NodeTierSlabReceipt> {
        self.slabs.iter().map(|slab| slab.receipt())
    }

    /// The slab receipt and source interval in the exact order used by the
    /// physical model upload. No placement rows are rediscovered here.
    pub(super) fn canonical_runs<'a>(
        &'a self,
        draw: &'a Draw,
    ) -> impl Iterator<
        Item = (
            &'a mundus_world::hlod::node_packet::tier::NodeTierSlabReceipt,
            Range<u32>,
        ),
    > + 'a {
        draw.runs.values().map(|run| {
            (
                self.slabs[run.slab].receipt(),
                run.rows.start as u32..run.rows.end as u32,
            )
        })
    }

    pub(super) fn leaf(
        input: &CurrentForestTiers<'_>,
        node: HlodNode,
        geometry: &MeshStream,
        index: &SceneIndex,
    ) -> Option<Self> {
        (node.level() == HlodLevel::Cell128).then_some(())?;
        let parent = node.parent()?;
        let slab = input.slabs.get(&parent)?;
        let packet = slab.packet();
        if packet.parent() != parent || !packet.matches_request(input.request) {
            return None;
        }
        let ordinal = packet
            .children()
            .iter()
            .position(|child| child.node == node)?;
        let mut bounds: Option<Bounds> = None;
        let mut draws = BTreeMap::new();
        for (bucket_index, bucket) in packet.buckets().iter().enumerate() {
            let span = &bucket.children[ordinal];
            if span.rows.is_empty() {
                continue;
            }
            let span_bounds = span.bounds?;
            let rows = span.rows.end.checked_sub(span.rows.start)?;
            let material = material_from_bucket(bucket, index)?;
            let (mesh, lod, mesh_body, binding_mesh) = if let Some((key, variant)) =
                opaque_leaf_variant(
                    packet,
                    bucket,
                    bucket_index,
                    input.geometry_manifest,
                    geometry,
                ) {
                (
                    &variant.asset.mesh,
                    variant.level.variant_lod,
                    variant.asset.mesh_body.resource(),
                    BindingMesh::Far(key),
                )
            } else {
                (
                    &bucket.mesh,
                    bucket.mesh_lod,
                    bucket.mesh_body,
                    BindingMesh::lower(bucket),
                )
            };
            let key = NodeTierBinding {
                mesh: mesh.id.clone(),
                variant_lod: lod.try_into().ok()?,
                mesh_body: mesh_body.into(),
                material: bucket.material_fingerprint,
                indices: NonZeroU32::new(mesh.lods.get(lod)?.indices)?,
            };
            let span = span.rows.start as usize..span.rows.end as usize;
            let draw = Draw {
                mesh: binding_mesh,
                material,
                bounds: span_bounds,
                rows,
                runs: BTreeMap::from([(
                    (0, span.start),
                    Run {
                        slab: 0,
                        rows: span,
                        binding_rows: 0..rows,
                        bounds: span_bounds,
                    },
                )]),
            };
            if draws.insert(key, draw).is_some() {
                return None;
            }
            bounds = Some(bounds.map_or(span_bounds, |prior| Bounds {
                min: std::array::from_fn(|axis| prior.min[axis].min(span_bounds.min[axis])),
                max: std::array::from_fn(|axis| prior.max[axis].max(span_bounds.max[axis])),
            }));
        }
        Some(Self {
            node,
            bounds,
            slabs: vec![slab.clone()],
            draws,
        })
    }

    pub(super) fn current(
        input: &CurrentForestTiers<'_>,
        plan: &NodeTierPlan,
        geometry: &MeshStream,
        index: &SceneIndex,
    ) -> Option<Self> {
        if plan.request() != input.request
            || geometry.forest_geometry_manifest() != Some(input.geometry_manifest)
        {
            return None;
        }
        let node = plan.node();
        let slabs = plan
            .slabs()
            .iter()
            .map(|expected| {
                let node = HlodNode::new(HlodLevel::Cell256, expected.cell).ok()?;
                let slab = input.slabs.get(&node)?;
                (slab.receipt() == expected && slab.packet().matches_request(input.request))
                    .then(|| slab.clone())
            })
            .collect::<Option<Vec<_>>>()?;
        let draws = plan
            .draws()
            .iter()
            .map(|draw| {
                let mut bound = None;
                let mut binding_cursor = 0u32;
                let runs = draw
                    .runs
                    .iter()
                    .map(|run| {
                        let slab_index = usize::from(run.slab);
                        let (value, rows) = bind_run(
                            node.level(),
                            slabs.get(slab_index)?,
                            run,
                            &draw.binding,
                            geometry,
                            index,
                        )?;
                        if bound.as_ref().is_some_and(|previous| previous != &value) {
                            return None;
                        }
                        bound = Some(value);
                        let end = binding_cursor.checked_add(run.rows.end - run.rows.start)?;
                        let binding_rows = binding_cursor..end;
                        binding_cursor = end;
                        Some((
                            (slab_index, rows.start),
                            Run {
                                slab: slab_index,
                                rows,
                                binding_rows,
                                bounds: run.bounds,
                            },
                        ))
                    })
                    .collect::<Option<BTreeMap<_, _>>>()?;
                let (mesh, material) = bound?;
                (runs.len() == draw.runs.len()).then(|| {
                    (
                        draw.binding.clone(),
                        Draw {
                            mesh,
                            material,
                            bounds: draw.bounds,
                            rows: binding_cursor,
                            runs,
                        },
                    )
                })
            })
            .collect::<Option<BTreeMap<_, _>>>()?;
        (draws.len() == plan.draws().len()).then(|| Self {
            node,
            bounds: plan.bounds(),
            slabs,
            draws,
        })
    }

    fn visibility(
        &self,
        spatial: ForestSpatialTiers<'_>,
        frustum: &Frustum,
        geometry: &MeshStream,
    ) -> Option<Visibility> {
        let classifier = |bounds| classify(frustum, bounds);
        let mut result = Visibility::default();
        let Some(proxy) = spatial.proxy(self.node, classifier) else {
            return Some(result);
        };
        let mut all_inside = true;
        let mut prior_binding = None;
        let mut span_end = None;
        let mut valid = true;
        let cost = proxy.visit_visible_runs(classifier, |binding, item, slab| {
            let Some(draw) = self.draws.get(binding) else {
                valid = false;
                return;
            };
            let Some(run) = draw
                .runs
                .get(&(usize::from(item.slab), item.rows.start as usize))
            else {
                valid = false;
                return;
            };
            if !Arc::ptr_eq(slab, &self.slabs[run.slab]) {
                valid = false;
                return;
            }
            let rows = run.poses(&self.slabs).len() as u64;
            let indices = rows * u64::from(binding.indices.get());
            match draw.material.alpha {
                BaseAlpha::Opaque {} => result.opaque_indices += indices,
                BaseAlpha::Mask { .. } => result.mask_indices += indices,
                BaseAlpha::Blend { .. } => valid = false,
            }
            if prior_binding != Some(binding) {
                prior_binding = Some(binding);
                span_end = None;
                result.confirmed_mesh_bindings +=
                    usize::from(draw.mesh.confirmed(geometry).is_some());
            }
            if let Some(end) = span_end
                && run.binding_rows.start < end
            {
                valid = false;
            }
            if span_end != Some(run.binding_rows.start) {
                result.coalesced_ranges += 1;
            }
            span_end = Some(run.binding_rows.end);
            all_inside &= classifier(run.bounds) == ForestBoundsVisibility::Inside;
        });
        let authored = spatial.authored_cost(self.node)?;
        result.all_inside = all_inside && cost == authored && cost.rows != 0;
        result.visible_bindings = cost.bindings;
        result.canonical_ranges = cost.runs;
        result.visible_rows = cost.rows;
        (valid && result.opaque_indices + result.mask_indices == cost.indices).then_some(result)
    }
}

fn opaque_leaf_variant<'a>(
    packet: &NodePacket,
    bucket: &NodePacketBucket,
    bucket_index: usize,
    manifest: ResourceFingerprint,
    geometry: &'a MeshStream,
) -> Option<(ForestMeshKey, ForestGeometryVariant<'a>)> {
    if !matches!(bucket.alpha, BaseAlpha::Opaque {})
        || geometry.forest_geometry_manifest() != Some(manifest)
    {
        return None;
    }
    let mut bases = packet
        .bases()
        .iter()
        .filter(|base| base.bucket as usize == bucket_index);
    let (key, variant) = geometry.forest_geometry_variant(&bases.next()?.id, HlodLevel::Cell128)?;
    (variant.asset.matches_bucket(bucket)
        && variant.level.triangles < (bucket.mesh.lods.get(bucket.mesh_lod)?.indices / 3) as usize
        && bases.all(|base| {
            geometry
                .forest_geometry_variant(&base.id, HlodLevel::Cell128)
                .is_some_and(|(other, _)| other == key)
        }))
    .then_some((key, variant))
}

fn lower_bucket<'a>(packet: &'a NodePacket, rows: &Range<usize>) -> Option<&'a NodePacketBucket> {
    let index = packet
        .buckets()
        .partition_point(|bucket| bucket.parent.rows.end as usize <= rows.start);
    let bucket = packet.buckets().get(index)?;
    ((bucket.parent.rows.start as usize) <= rows.start
        && rows.end <= bucket.parent.rows.end as usize)
        .then_some(bucket)
}

fn bind_run(
    level: HlodLevel,
    slab: &NodeTierSlab,
    run: &NodeTierRun,
    expected: &NodeTierBinding,
    geometry: &MeshStream,
    index: &SceneIndex,
) -> Option<((BindingMesh, Material), Range<usize>)> {
    let rows = run.rows.start as usize..run.rows.end as usize;
    let packet = slab.packet();
    if rows.is_empty() || packet.poses().get(rows.clone()).is_none() {
        return None;
    }
    let bucket = lower_bucket(packet, &rows)?;
    if matches!(bucket.alpha, BaseAlpha::Blend { .. }) {
        return None;
    }
    let base = packet
        .bases()
        .get(packet.members().get(rows.start)?.base as usize)?;
    let (key, variant) = geometry.forest_geometry_variant(&base.id, level)?;
    let mesh = &variant.asset.mesh;
    if !variant.asset.matches_bucket(bucket)
        || variant.asset.source_material != expected.material
        || mesh.id != expected.mesh
        || NodeTierPayload::from(variant.asset.mesh_body.resource()) != expected.mesh_body
        || variant.level.variant_lod != expected.variant_lod as usize
        || mesh.lods.get(variant.level.variant_lod)?.indices != expected.indices.get()
    {
        return None;
    }
    let stock_indices = bucket.mesh.lods.get(bucket.mesh_lod)?.indices;
    let binding = if expected.indices.get() == stock_indices {
        BindingMesh::lower(bucket)
    } else {
        BindingMesh::Far(key)
    };
    Some(((binding, material_from_bucket(bucket, index)?), rows))
}

pub(super) fn material_from_bucket(
    bucket: &NodePacketBucket,
    index: &SceneIndex,
) -> Option<Material> {
    if matches!(bucket.alpha, BaseAlpha::Blend { .. }) {
        return None;
    }
    let textures = MaterialTextures::for_bucket(bucket, &index.2)?;
    Some(Material {
        color: bucket.color,
        alpha: bucket.alpha,
        textures,
    })
}

fn classify(frustum: &Frustum, bounds: Bounds) -> ForestBoundsVisibility {
    let aabb = Aabb::from_min_max(Vec3::from_array(bounds.min), Vec3::from_array(bounds.max));
    if frustum.contains_aabb_identity(&aabb) {
        ForestBoundsVisibility::Inside
    } else if frustum.intersects_obb_identity(&aabb) {
        ForestBoundsVisibility::Intersecting
    } else {
        ForestBoundsVisibility::Outside
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Visibility {
    all_inside: bool,
    visible_bindings: usize,
    confirmed_mesh_bindings: usize,
    canonical_ranges: usize,
    /// Contiguous spans if each binding resides in one gathered model buffer.
    coalesced_ranges: usize,
    visible_rows: u64,
    opaque_indices: u64,
    mask_indices: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Projection {
    visibility: Option<Visibility>,
    prefetch: Option<ForestSpatialPrefetch>,
    enter: bool,
    stay: bool,
}

struct Prepared {
    eye: Entity,
    space: String,
    source: Weak<PlacementPages>,
    scope: ForestTierScope,
    layouts: BTreeMap<HlodNode, Option<(Layout, Option<Projection>)>>,
}

#[derive(Resource, Default)]
struct UpperLayouts(Option<Prepared>);

pub(super) fn draw_requested() -> bool {
    std::env::var("MUNDUS_FOREST_UPPER_DRAW").as_deref() == Ok("1")
}

pub(super) fn install_evidence(app: &mut App) {
    let draw = draw_requested();
    let prepare_models = draw || std::env::var("MUNDUS_FOREST_UPPER_MODELS").as_deref() == Ok("1");
    if !prepare_models && std::env::var("MUNDUS_FOREST_MAIN_RECEIPTS").as_deref() != Ok("1") {
        return;
    }
    app.init_resource::<UpperLayouts>()
        .add_systems(PostUpdate, observe.after(VisibilitySystems::UpdateFrusta));
    if prepare_models {
        models::install(app);
    }
    if draw {
        transaction::install(app);
    }
}

fn observe(
    startup: Option<Res<ForestTierStartup>>,
    stream: Res<Stream>,
    geometry: Res<MeshStream>,
    index: Res<SceneIndex>,
    pilot: Res<Pilot>,
    eye: Query<
        (Entity, &Camera, &RenderTarget, &GlobalTransform, &Frustum),
        (
            With<MainEye>,
            With<DeferredPrepass>,
            With<NoIndirectDrawing>,
        ),
    >,
    mut layouts: ResMut<UpperLayouts>,
) {
    let prepared = &mut layouts.0;
    let Some(startup) = startup else {
        *prepared = None;
        return;
    };
    let Ok((camera, view, target, transform, frustum)) = eye.single() else {
        *prepared = None;
        return;
    };
    if !view.is_active || !matches!(target, RenderTarget::Window(WindowRef::Primary)) {
        *prepared = None;
        return;
    }
    let current = startup.with_current_tiers(&stream, |input| {
        let Some(spatial) = input.spatial else { return false };
        if input.space != pilot.space || geometry.forest_geometry_manifest() != Some(input.geometry_manifest) {
            return false;
        }
        let same = prepared.as_ref().is_some_and(|previous| previous.eye == camera
            && previous.source.as_ptr() == Arc::as_ptr(input.source)
            && previous.scope == spatial.scope());
        if !same {
            *prepared = Some(Prepared {
                eye: camera,
                space: input.space.to_owned(),
                source: Arc::downgrade(input.source),
                scope: spatial.scope(),
                layouts: BTreeMap::new(),
            });
        }
        let Some(prepared) = prepared.as_mut() else { return false };
        // The worker bounds the closure. Bind one authored plan per update.
        if let Some((&node, plan)) = input.plans.iter().find(|(node, _)| {
            matches!(node.level(), HlodLevel::Cell512 | HlodLevel::Cell1024) && !prepared.layouts.contains_key(node)
        }) {
            let layout = Layout::current(&input, plan, &geometry, &index);
            if layout.is_none() {
                warn!(?node, request = ?input.request, "forest upper layout unavailable");
            }
            prepared.layouts.insert(node, layout.map(|layout| (layout, None)));
        }
        for (layout, previous) in prepared.layouts.values_mut().filter_map(Option::as_mut) {
            let (enter, stay) = spatial.proxy_admission(layout.node, transform.translation().to_array()).unwrap_or_default();
            let projected = Projection {
                enter,
                stay,
                visibility: layout.visibility(spatial, frustum, &geometry),
                prefetch: spatial.prefetch(
                    layout.node, transform.translation().to_array(),
                    |bounds| classify(frustum, bounds),
                ),
            };
            if *previous != Some(projected) {
                *previous = Some(projected);
                info!(
                    ?camera,
                    room = ?input.room,
                    node = ?layout.node,
                    request = ?input.request,
                    distance = ?layout.bounds.and_then(|bounds| HlodDistance::to_bounds(transform.translation().to_array(), bounds).ok()),
                    ?projected,
                    "forest upper authored run candidates"
                );
            }
        }
        true
    });
    if current != Some(true) {
        *prepared = None;
    }
}
