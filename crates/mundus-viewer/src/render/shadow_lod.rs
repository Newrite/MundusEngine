//! Optional rigid geometry selection for camera-owned far exterior sun cascades.
pub(crate) mod depth_probe;
pub(crate) mod local;
pub(super) mod near_receiver;
pub(crate) mod products;
mod tile_arena;
#[allow(
    dead_code,
    reason = "static receiver publication requires a certified overlay"
)]
mod tile_atlas;
#[allow(
    dead_code,
    reason = "static receiver publication requires a certified overlay"
)]
mod tile_atlas_gpu;
#[allow(
    dead_code,
    reason = "the tile producer consumes the live atlas after uploader warm-up"
)]
mod tile_coverage;
mod tile_draws;
pub(crate) mod tile_export;
mod tile_geometry;
mod tile_group_proofs;
mod tile_optics;
#[allow(
    dead_code,
    reason = "the raster producer consumes the acknowledged upload census"
)]
mod tile_pages;
#[allow(
    dead_code,
    reason = "the raster producer consumes the acknowledged upload census"
)]
#[allow(
    dead_code,
    reason = "the raster producer consumes prepared current caster generations"
)]
mod tile_payload;
mod tile_pipeline;
mod tile_producer;
#[allow(
    dead_code,
    reason = "the complete live overlay owns receiver-table activation"
)]
mod tile_receiver;
pub(crate) mod tile_restore;
mod tile_runtime;
mod tile_selected;
mod tile_timing;
mod tile_transfer;
#[allow(
    dead_code,
    reason = "the raster producer consumes the published caster arena"
)]
mod tile_upload;
use super::Surface;
use crate::{
    Pilot,
    config::StaticShadowLod,
    geometry::{MeshStream, RigidShadowLevels, shadow::TierShadowMaterial},
    stream::{PlacementDemand, Stream},
};
use bevy::{
    app::SubApp,
    ecs::query::QueryState,
    pbr::{
        ExtractedDirectionalLight, LightEntity, PlanarBinding, PlanarShadowFootprints,
        PlanarWaterCapture, PlanarWaterReceiver, ShadowOverlayView, ShadowView,
        StaticMeshShadowLods, ViewLightEntities, ViewShadowBindings,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        camera::{ExtractedCamera, MipBias},
        mesh::{RenderMesh, allocator::MeshAllocator},
        occlusion_culling::OcclusionCulling,
        render_asset::RenderAssets,
        sync_world::MainEntity,
        view::{ExtractedView, NoIndirectDrawing, RetainedViewEntity},
    },
};
use bevy::{
    pbr::{PairedIndexSource, PairedShadowCards, PairedShadowView, Shadow},
    platform::collections::{HashMap, HashSet},
    render::{
        render_phase::ViewBinnedRenderPhases,
        render_resource::{CachedRenderPipelineId, PipelineCache},
        renderer::RenderDevice,
    },
};
use std::any::TypeId;

#[derive(Resource)]
struct Candidates {
    policy: StaticShadowLod,
    refines_main_c3: bool,
    camera_sun: Option<(Entity, Entity)>,
    assets: Vec<(usize, RigidShadowLevels)>,
    resident: Vec<ResidentAsset>,
    opaque_families: Vec<Vec<(usize, AssetId<Mesh>, f32)>>,
    opaque_families_enabled: bool,
    opaque_families_changed: bool,
    singleton_c3_error_texels: Option<f32>,
    stock_meshes_pending: bool,
    materials: HashMap<AssetId<Mesh>, TierShadowMaterial>,
    capture_frame: Option<u64>,
    paired: Option<AssetId<Mesh>>,
    paired_c2: HashSet<AssetId<Mesh>>,
    paired_c2_category: HashMap<AssetId<Mesh>, usize>,
    paired_c2_category_frame: Option<u64>,
    paired_c3: HashSet<AssetId<Mesh>>,
    paired_mirror_c3: HashSet<AssetId<Mesh>>,
    paired_sources: HashMap<AssetId<Mesh>, PairedIndexSource>,
    paired_gpu_bytes: u64,
}

impl Candidates {
    fn compatible_materials(&self, source: AssetId<Mesh>, target: AssetId<Mesh>) -> bool {
        match (self.materials.get(&source), self.materials.get(&target)) {
            (None, None) => true,
            (Some(source), Some(target)) => source.compatible(*target),
            _ => false,
        }
    }

    fn fixed_main_geometry(&self, cascade: u32) -> bool {
        match cascade {
            2 => {
                self.policy.cooked_c2_restore.is_some()
                    || self
                        .policy
                        .cooked_restore
                        .as_ref()
                        .is_some_and(|restore| restore.c2_resident_layers.is_some())
            }
            3 => self.policy.cooked_upload.is_some() || self.refines_main_c3,
            _ => true,
        }
    }
}

#[derive(Default)]
struct ResidentAsset {
    slot: Option<usize>,
    levels: Vec<(usize, AssetId<Mesh>, f32)>,
}

#[derive(Default)]
struct PairedBins {
    sources: HashSet<AssetId<Mesh>>,
    replacements: HashMap<AssetId<Mesh>, AssetId<Mesh>>,
    pipelines: HashSet<CachedRenderPipelineId>,
}

#[derive(SystemSet, Debug, Hash, PartialEq, Eq, Clone)]
pub(super) struct PrepareShadowLods;

#[derive(SystemSet, Debug, Hash, PartialEq, Eq, Clone)]
pub(super) struct ExtractShadowCandidates;

#[derive(SystemSet, Debug, Hash, PartialEq, Eq, Clone)]
struct SelectPrimaryShadowLod;

#[derive(SystemSet, Debug, Hash, PartialEq, Eq, Clone)]
struct SelectFarShadowLods;

fn configure_lod_schedule(render: &mut SubApp, before_queue: bool) {
    // Far views, paired cards and diagnostics depend on late model and material preparation.
    render.configure_sets(
        Render,
        (
            PrepareShadowLods
                .after(RenderSystems::Prepare)
                .before(bevy::pbr::PrepareDirectionalGpuScene),
            SelectFarShadowLods
                .in_set(PrepareShadowLods)
                .after(SelectPrimaryShadowLod),
        ),
    );
    if before_queue {
        // The primary selector only reads extracted light views and prepared mesh allocations.
        // Early receivers and stock draws see the same current primary candidate map.
        render.configure_sets(
            Render,
            SelectPrimaryShadowLod
                .after(RenderSystems::Specialize)
                .before(RenderSystems::PrepareViews),
        );
    } else {
        render.configure_sets(Render, SelectPrimaryShadowLod.in_set(PrepareShadowLods));
    }
}

pub(crate) fn install(
    app: &mut App,
    policy: StaticShadowLod,
    terrain_omission: bool,
    cull_receivers: bool,
) {
    crate::geometry::install_authored_mesh_tracking(app);
    let spatial_shadows = app
        .world()
        .get_resource::<crate::config::ExteriorView>()
        .and_then(|view| view.shadows)
        .is_some_and(|shadows| shadows.forest_hlod.is_some());
    let selects_opaque = policy.far_opaque_error_texels.is_some();
    let has_material_lods = app
        .world()
        .resource::<crate::SceneIndex>()
        .0
        .base_objects
        .iter()
        .any(|base| !base.lod_materials.is_empty());
    configure_lod_schedule(
        app.sub_app_mut(RenderApp),
        policy.primary_c3_lod_before_queue || spatial_shadows || selects_opaque,
    );
    if terrain_omission {
        app.sub_app_mut(RenderApp)
            .insert_resource(bevy::pbr::LateDirectionalShadowRefinement);
        depth_probe::install_terrain_omission(app);
    }
    depth_probe::install(app);
    if let Some(upload) = policy.cooked_upload {
        if let Some(target) = policy.selected_opaque_c3.clone() {
            tile_runtime::install_selected(app, upload, target, policy.cooked_restore.is_some());
        } else if policy.cooked_restore.is_some() {
            tile_runtime::install_restored_receiver(app, upload);
        } else {
            tile_runtime::install(app, upload);
        }
    }
    crate::geometry::shadow::install(app, &policy);
    let refinement = policy
        .ordinary_receiver_refinement()
        .filter(|_| cull_receivers);
    if let Some(refinement) = refinement {
        app.sub_app_mut(RenderApp)
            .insert_resource(bevy::pbr::LateDirectionalShadowRefinement)
            .insert_resource(near_receiver::NearReceiverRefinement::new(refinement))
            .add_systems(
                Render,
                near_receiver::prepare
                    .in_set(PrepareShadowLods)
                    .after(SelectPrimaryShadowLod),
            );
    }
    app.sub_app_mut(RenderApp)
        .add_systems(Render, prepare.in_set(SelectPrimaryShadowLod));
    if policy.far_cascade_lods || spatial_shadows || selects_opaque || has_material_lods {
        app.sub_app_mut(RenderApp).add_systems(
            Render,
            prepare_main_far
                .in_set(SelectPrimaryShadowLod)
                .after(prepare),
        );
    }
    if policy.far_cascade_lods
        || policy.c3_max_error_texels.is_some()
        || selects_opaque
        || has_material_lods
    {
        app.sub_app_mut(RenderApp)
            .add_systems(Render, prepare_far.in_set(SelectFarShadowLods));
    }
    if policy.prepares_paired_masks() {
        app.sub_app_mut(RenderApp)
            .insert_resource(PairedShadowCards::new(policy.paired_mask_pipeline_at_draw))
            .add_systems(
                Render,
                prepare_paired
                    .after(PrepareShadowLods)
                    .before(bevy::pbr::PrepareDirectionalGpuScene),
            )
            .add_systems(
                Render,
                report_paired
                    .after(RenderSystems::Render)
                    .before(RenderSystems::Cleanup),
            );
    }
    app.sub_app_mut(RenderApp)
        .insert_resource(Candidates {
            refines_main_c3: refinement.is_some(),
            assets: Vec::with_capacity(policy.mesh_ids.len()),
            resident: Vec::new(),
            opaque_families: Vec::new(),
            opaque_families_enabled: false,
            opaque_families_changed: false,
            singleton_c3_error_texels: None,
            stock_meshes_pending: false,
            materials: HashMap::default(),
            policy,
            camera_sun: None,
            capture_frame: None,
            paired: None,
            paired_c2: HashSet::default(),
            paired_c2_category: HashMap::default(),
            paired_c2_category_frame: None,
            paired_c3: HashSet::default(),
            paired_mirror_c3: HashSet::default(),
            paired_sources: HashMap::default(),
            paired_gpu_bytes: 0,
        })
        .init_resource::<StaticMeshShadowLods>()
        .add_systems(ExtractSchedule, extract.in_set(ExtractShadowCandidates));
    app.sub_app_mut(RenderApp)
        .world_mut()
        .resource_mut::<StaticMeshShadowLods>()
        .register_directional_selector();
}

fn extract(
    surface: Extract<Option<Res<Surface>>>,
    pilot: Extract<Res<Pilot>>,
    stream: Extract<Res<Stream>>,
    demand: Extract<Option<Res<PlacementDemand>>>,
    meshes: Extract<Res<MeshStream>>,
    mut mesh_events: Extract<MessageReader<AssetEvent<Mesh>>>,
    capture: Extract<Option<Res<crate::spawn_capture::SpawnCapture>>>,
    mut refinement: Option<ResMut<near_receiver::NearReceiverRefinement>>,
    mut candidates: ResMut<Candidates>,
    receivers: Extract<Query<&PlanarWaterReceiver>>,
    mut cards: Option<ResMut<PairedShadowCards>>,
) {
    let c = &mut *candidates;
    c.assets.clear();
    c.materials.clear();
    c.capture_frame = capture
        .as_ref()
        .and_then(|c| c.requested_frame())
        .filter(|&frame| frame == meshes.frame());
    c.camera_sun = surface
        .as_ref()
        .and_then(|s| Some((s.main_camera, stream.exterior_sun(&pilot.space)?)));
    let radial = demand.as_ref().is_some_and(|demand| demand.uses_radial_demand());
    c.singleton_c3_error_texels = (radial && !c.fixed_main_geometry(3))
        .then_some(c.policy.c3_max_error_texels)
        .flatten();
    let compact_only = c.policy.far_opaque_error_texels.is_some();
    let enabled = c.camera_sun.is_some() && (compact_only || c.singleton_c3_error_texels.is_some());
    let assets_changed = mesh_events.read().fold(false, |changed, event| {
        changed || !matches!(event, AssetEvent::LoadedWithDependencies { .. })
    });
    let pending = meshes.stock_meshes_pending();
    let was_pending = std::mem::replace(&mut c.stock_meshes_pending, pending);
    c.opaque_families_changed = enabled != c.opaque_families_enabled
        || enabled && (compact_only || assets_changed || pending || was_pending);
    c.opaque_families_enabled = enabled;
    if enabled && c.opaque_families_changed {
        meshes.resident_opaque_shadow_families(&mut c.opaque_families, compact_only);
        let mut count = 0;
        for index in 0..c.opaque_families.len() {
            if c.opaque_families[index]
                .iter()
                .all(|&(_, mesh, _)| meshes.shadow_material(mesh).is_none())
            {
                c.opaque_families.swap(count, index);
                count += 1;
            }
        }
        c.opaque_families.truncate(count);
    } else if !enabled {
        c.opaque_families.clear();
    }
    c.paired = if c.camera_sun.is_some() && c.policy.paired_mask_indices.is_some() {
        meshes.paired_shadow_source()
    } else {
        None
    };
    c.paired_c2.clear();
    c.paired_c2_category.clear();
    c.paired_c2_category_frame = (c.policy.paired_mask_c2_category
        && bevy::log::tracing::enabled!(bevy::log::Level::DEBUG))
    .then(|| meshes.frame());
    c.paired_c3.clear();
    c.paired_mirror_c3.clear();
    c.paired_sources.clear();
    c.paired_gpu_bytes = meshes.paired_gpu_bytes();
    if c.policy.check_cooked_source_geometry() || refinement.is_some() {
        c.resident
            .resize_with(c.policy.mesh_ids.len(), ResidentAsset::default);
        for (asset, id) in c.resident.iter_mut().zip(&c.policy.mesh_ids) {
            asset.slot = meshes.resident_shadow_levels(id, &mut asset.levels);
        }
    }
    if let Some(refinement) = &mut refinement {
        refinement.ready_meshes.clear();
        refinement.ready_meshes.extend(
            c.resident
                .iter()
                .flat_map(|asset| asset.levels.iter().map(|(_, mesh, _)| *mesh)),
        );
    }
    if c.camera_sun.is_some() {
        c.paired_c2.extend(meshes.paired_c2_shadow_sources());
        meshes.visit_paired_c2_category_sources(|id, level, certified| {
            c.paired_c2_category.insert(id, level);
            if certified {
                c.paired_c2.insert(id);
            }
        });
        c.paired_c3.extend(meshes.paired_c3_shadow_sources());
        c.paired_mirror_c3
            .extend(meshes.paired_mirror_c3_shadow_sources());
        c.assets.extend(
            c.policy
                .mesh_ids
                .iter()
                .enumerate()
                .filter_map(|(i, id)| Some((i, meshes.rigid_shadow_levels(id)?))),
        );
        c.materials.extend(
            c.assets
                .iter()
                .flat_map(|(_, levels)| {
                    levels
                        .iter()
                        .flatten()
                        .filter_map(|&(mesh, _)| Some((mesh, meshes.shadow_material(mesh)?)))
                })
                .chain(c.resident.iter().flat_map(|asset| {
                    asset
                        .levels
                        .iter()
                        .filter_map(|&(_, mesh, _)| Some((mesh, meshes.shadow_material(mesh)?)))
                })),
        );
    }
    c.paired_sources
        .extend(meshes.paired_index_sources().map(|(id, source)| {
            let needed = c.paired == Some(id)
                || c.paired_c2.contains(&id)
                || c.paired_c3.contains(&id)
                || c.paired_mirror_c3.contains(&id);
            (
                id,
                PairedIndexSource {
                    certificate: source.certificate,
                    indices: needed.then(|| source.indices.clone()).flatten(),
                },
            )
        }));
    if let Some(cards) = cards.as_deref_mut() {
        let Some((eye, sun)) = c.camera_sun else {
            cards.declare_queue_candidates([]);
            cards.declare_category_c2_candidates([]);
            return;
        };
        let scope = |camera: Entity, cascade| {
            bevy::render::view::RetainedViewEntity::new(sun.into(), Some(camera.into()), cascade)
        };
        let mirror = receivers
            .get(eye)
            .ok()
            .filter(|link| link.0.eye == eye)
            .map(|link| link.0.mirror);
        let main_c2 = c.paired_c2.iter().map(|&mesh| (scope(eye, 2), mesh));
        let main_c3 = c
            .paired_c3
            .iter()
            .copied()
            .chain(c.paired)
            .map(|mesh| (scope(eye, 3), mesh));
        let mirror_c3 = c
            .paired_mirror_c3
            .iter()
            .filter_map(|&mesh| Some((scope(mirror?, 3), mesh)));
        cards.declare_queue_candidates(
            main_c2
                .chain(main_c3)
                .chain(mirror_c3)
                .filter(|(_, mesh)| c.paired_sources.contains_key(mesh)),
        );
        cards.declare_category_c2_candidates(c.paired_c2_category.keys().filter_map(|&mesh| {
            let pair = c.paired_sources.get(&mesh)?;
            c.paired_c2
                .contains(&mesh)
                .then_some((scope(eye, 2), mesh, pair.certificate))
        }));
    }
}

fn stage_primary_cards(world: &World, c: &Candidates, cards: &mut PairedShadowCards) {
    let choices = world.resource::<StaticMeshShadowLods>();
    let source = c
        .paired
        .and_then(|id| Some((id, c.paired_sources.get(&id)?.certificate.count)));
    if let Some(frame) = c.capture_frame {
        info!(
            "c3_card_source frame={frame} owner={:?} view={:?} source_indices={:?}",
            c.camera_sun,
            choices.prepared_view(),
            source
        );
    }
    let Some((source, count)) = source else {
        return;
    };
    let Some(entity) = choices.prepared_view() else {
        return;
    };
    if world.get::<ShadowView>(entity).is_none() {
        return;
    }
    let Some(view) = world.get::<ExtractedView>(entity) else {
        return;
    };
    let phases = world.resource::<ViewBinnedRenderPhases<Shadow>>();
    let Some(phase) = phases.get(&view.retained_view_entity) else {
        return;
    };
    let meshes = world.resource::<RenderAssets<RenderMesh>>();
    if !paired_render_mesh(meshes.get(source), count) {
        return;
    }
    let pipelines = phase.unbatchable_meshes.keys().filter_map(|(batch, bin)| {
        (bin.asset_id.type_id() == TypeId::of::<Mesh>()
            && choices.effective_candidate(bin.asset_id.typed::<Mesh>()) == source)
            .then_some(batch.pipeline)
    });
    cards.prepare_primary(entity, source, pipelines, world.resource::<PipelineCache>());
}

fn paired_render_mesh(mesh: Option<&RenderMesh>, index_count: u32) -> bool {
    mesh.is_some_and(|mesh| {
        !mesh.has_morph_targets()
            && !mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
            && !mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
            && mesh.layout.0.get_attribute_compression().is_empty()
            && matches!(mesh.buffer_info, bevy::render::mesh::RenderMeshBufferInfo::Indexed{count,index_format:bevy::render::render_resource::IndexFormat::Uint32} if u64::from(count)==u64::from(index_count)*2)
    })
}

fn prepare_paired(
    world: &mut World,
    cameras: &mut QueryState<ShadowCamera<'static>, With<ExtractedCamera>>,
    mirrors: &mut QueryState<MirrorCamera<'static>, With<ExtractedCamera>>,
    mut bins: Local<[PairedBins; 3]>,
) {
    for bins in &mut *bins {
        bins.sources.clear();
        bins.replacements.clear();
        bins.pipelines.clear();
    }
    world.resource_scope(|world, mut cards: Mut<PairedShadowCards>| {
        let c = world.resource::<Candidates>();
        cards.begin(
            |id, certificate| {
                c.paired_sources
                    .get(&id)
                    .is_some_and(|source| source.certificate == certificate)
            },
            c.capture_frame,
        );
        cards.measure_main_c2(c.paired_c2_category_frame);
        stage_primary_cards(world, c, &mut cards);
        let assigned = (|| {
            let (main, sun) = c.camera_sun?;
            if c.paired_c2.is_empty() && c.paired_c2_category.is_empty()
                && c.paired_c3.is_empty() && c.paired_mirror_c3.is_empty() {
                return None;
            }
            let camera = cameras
                .iter(world)
                .find(|(_, view, _, _)| owns_camera(view.retained_view_entity, main))?;
            let mirror = (!c.paired_mirror_c3.is_empty())
                .then(|| linked_mirror_camera(world, main, camera.0, mirrors))
                .flatten();
            Some((camera, mirror, sun))
        })();
        let mut prepared = [None; 3];
        if let Some((camera, mirror, sun)) = assigned {
            let (phases, meshes, allocator, lods) = (
                world.resource::<ViewBinnedRenderPhases<Shadow>>(),
                world.resource::<RenderAssets<RenderMesh>>(),
                world.resource::<MeshAllocator>(),
                world.resource::<StaticMeshShadowLods>(),
            );
            let mirror_c3 = mirror.and_then(|mirror| scissored_mirror_c3(world, mirror, sun));
            let direct = far_cascades(world, camera, sun, 2..=3).map(|(view, _, _)| (view, false));
            for (entity, mirror) in direct.chain(mirror_c3.map(|(view, _)| (view.view, true))) {
                let Some(view) = world.get::<ExtractedView>(entity) else {
                    continue;
                };
                let cascade = view.retained_view_entity.subview_index;
                let (slot, wanted) = if mirror {
                    (2, &c.paired_mirror_c3)
                } else if cascade == 2 {
                    (0, &c.paired_c2)
                } else if lods.prepared_view() == Some(entity) {
                    (1, &c.paired_c3)
                } else {
                    continue;
                };
                let category_c2 = slot == 0 && c.policy.paired_mask_c2_category;
                if (wanted.is_empty() && !category_c2)
                    || world
                        .get::<MipBias>(entity)
                        .is_some_and(|bias| bias.0 != 0.)
                {
                    continue;
                }
                let Some(phase) = phases.get(&view.retained_view_entity) else {
                    continue;
                };
                let bins = &mut bins[slot];
                bins.replacements.extend(lods.candidates(entity));
                let legacy = cards.legacy_source(entity);
                let mut category_candidates = [0usize; 3];
                for (batch, bin) in phase.unbatchable_meshes.keys() {
                    if bin.asset_id.type_id() != TypeId::of::<Mesh>() {
                        continue;
                    }
                    let original = bin.asset_id.typed::<Mesh>();
                    let id = bins
                        .replacements
                        .get(&original)
                        .copied()
                        .unwrap_or(original);
                    // The authored LOD choice may fail its draw-time material
                    // check. Prepare the exact original too when C2 can use it.
                    for id in [Some(id), (category_c2 && original != id).then_some(original)].into_iter().flatten() {
                        let category = category_c2 && c.paired_c2_category.contains_key(&id);
                        if Some(id) == legacy || !wanted.contains(&id) {
                            category_candidates[0] += usize::from(category);
                            continue;
                        }
                        if !bins.sources.contains(&id) {
                            let Some(source) = c.paired_sources.get(&id) else { continue; };
                            if !paired_render_mesh(meshes.get(id), source.certificate.count)
                                || allocator.mesh_vertex_slice(&id).is_none()
                                || allocator.mesh_index_slice(&id).is_none()
                            {
                                category_candidates[1] += usize::from(category);
                                continue;
                            }
                            bins.sources.insert(id);
                        }
                        category_candidates[2] += usize::from(category);
                        bins.pipelines.insert(batch.pipeline);
                    }
                }
                if category_c2 && let Some(mesh_frame) = c.paired_c2_category_frame {
                    let [uncertified_bins, waiting_geometry_bins, qualified_bins] = category_candidates;
                    debug!(mesh_frame, view = ?entity, uncertified_bins, waiting_geometry_bins, qualified_bins,
                        "category C2 pair phase qualification");
                }
                prepared[slot] = Some(entity);
            }
        }
        cards.prepare_cascades(
            c.paired,
            core::array::from_fn(|slot| {
                Some(PairedShadowView {
                    entity: prepared[slot]?,
                    sources: &bins[slot].sources,
                    pipelines: &bins[slot].pipelines,
                })
            }),
            &c.paired_sources,
            (
                world.resource::<PipelineCache>(),
                world.resource::<RenderDevice>(),
            ),
            c.paired_gpu_bytes,
            c.policy.paired_mask_c2_category,
        );
        // The GPU cache retains only certificates. Drop upload inputs at the end
        // of this prepare pass so they cannot pin an optional CPU payload.
        world.resource_mut::<Candidates>().paired_sources.clear();
    });
}

fn report_paired(c: Res<PairedShadowCards>, candidates: Res<Candidates>) {
    for (frame, view, source, draws, triangles, _, index_bytes) in c.main_c2_measurements() {
        if draws == 0 {
            continue;
        }
        debug!(mesh_frame = frame, ?view, source = %crate::geometry::handle_text(source),
            effective_lod = ?candidates.paired_c2_category.get(&source), draws,
            submitted_indices = triangles * 3, eliminated_indices = triangles * 3, index_bytes,
            "category C2 paired mask submitted");
    }
    if let Some((frame, draws, triangles, ns)) = c.measurement() {
        info!(
            "paired_mask_shadow mesh_frame={frame} draws={draws} alternate_pipeline_sets={draws} indexed_triangles={triangles} eliminated_indices={} command_encode_ns={ns}",
            triangles * 3
        );
    }
    for cascade in [2, 3] {
        for (frame, view, source, draws, triangles, ns, index_bytes) in
            c.cascade_measurements(cascade)
        {
            info!(
                "c{cascade}_paired_mask_shadow mesh_frame={frame} view={view:?} source={} draws={draws} indexed_triangles={triangles} eliminated_indices={} command_encode_ns={ns} index_bytes={index_bytes}",
                crate::geometry::handle_text(source),
                triangles * 3
            );
        }
    }
    for (frame, view, source, draws, triangles, ns, index_bytes) in c.mirror_measurements() {
        info!(
            "mirror_c3_paired_mask_shadow mesh_frame={frame} view={view:?} source={} draws={draws} indexed_triangles={triangles} eliminated_indices={} command_encode_ns={ns} index_bytes={index_bytes}",
            crate::geometry::handle_text(source),
            triangles * 3
        );
    }
}

// Both errors are relative to the authored reference mesh. With rigid poses
// the conservative world-space displacement bound is their sum.
pub(crate) fn within_error(source: f32, target: f32, texel: f32, budget: f32) -> bool {
    texel.is_finite()
        && texel > 0.
        && f64::from(source) + f64::from(target) <= f64::from(texel) * f64::from(budget)
}

// Confirmed levels are unique and coarsest first. Only earlier entries can
// reduce a source draw. An unprepared target falls through to the next level.
fn select(
    levels: &[Option<(AssetId<Mesh>, f32)>],
    texel: f32,
    budget: f32,
    mut prepare: impl FnMut(AssetId<Mesh>, AssetId<Mesh>) -> bool,
) {
    for (i, &entry) in levels.iter().enumerate() {
        let Some((source, source_error)) = entry else {
            continue;
        };
        for &(target, target_error) in levels[..i].iter().flatten() {
            if within_error(source_error, target_error, texel, budget) && prepare(source, target) {
                break;
            }
        }
    }
}

type DirectShadow = (
    With<ShadowView>,
    With<NoIndirectDrawing>,
    Without<OcclusionCulling>,
);

fn prepare(
    c: Res<Candidates>,
    frame: Res<bevy::diagnostic::FrameCount>,
    mut choices: ResMut<StaticMeshShadowLods>,
    cameras: Query<(Entity, &MainEntity, &ViewLightEntities)>,
    views: Query<(&LightEntity, &ExtractedView), DirectShadow>,
    lights: Query<&ExtractedDirectionalLight>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
) {
    let primary = c.camera_sun.and_then(|(main, sun)| {
        if c.assets.is_empty() && c.opaque_families.is_empty() {
            return None;
        }
        let (owner, _, assigned) = cameras.iter().find(|(_, id, _)| id.id() == main)?;
        assigned.lights.iter().find_map(|&entity| {
            let (
                LightEntity::Directional {
                    light_entity,
                    cascade_index: 3,
                },
                view,
            ) = views.get(entity).ok()?
            else {
                return None;
            };
            if !owned_fourth_cascade(view.retained_view_entity, main, sun) {
                return None;
            }
            let cascade = lights
                .get(*light_entity)
                .ok()?
                .cascades
                .get(&owner)?
                .get(3)?;
            Some((entity, view, cascade.texel_size))
        })
    });
    choices.begin(frame.0, primary.map(|(entity, _, _)| entity));
    if c.opaque_families_changed {
        choices.clear_opaque_families();
        for family in &c.opaque_families {
            choices.add_opaque_family(family);
        }
    }
    if let Some((entity, view, texel)) = primary {
        set_opaque_error(&c, &mut choices, entity, view);
        if let Some(limit) = c.singleton_c3_error_texels
            && let Some(pitch) = directional_texel_size(&view.clip_from_view, view.viewport)
        {
            choices.set_singleton_opaque_error(entity, (pitch * f64::from(limit)) as f32);
        }
        select_view(
            &c,
            &mut choices,
            entity,
            CascadeLod {
                texel,
                error_texels: c.policy.error_texels(3),
                source_material_lods: true,
                opaque_casters: !c.fixed_main_geometry(3),
            },
            &meshes,
            &allocator,
        );
    }
}

/// Orthographic world-space pitch of the finer physical atlas axis.
fn directional_texel_size(clip: &Mat4, viewport: UVec4) -> Option<f64> {
    let width = f64::from(clip.x_axis.x.abs()) * f64::from(viewport.z);
    let height = f64::from(clip.y_axis.y.abs()) * f64::from(viewport.w);
    (width.is_finite() && height.is_finite() && width > 0. && height > 0.)
        .then(|| 2. / width.max(height))
}

fn set_opaque_error(
    c: &Candidates,
    choices: &mut StaticMeshShadowLods,
    entity: Entity,
    view: &ExtractedView,
) {
    let Some(limit) = c.policy.far_opaque_error_texels else {
        return;
    };
    let retained = view.retained_view_entity;
    let main_eye = c.camera_sun.is_some_and(|(main, _)| {
        retained
            .auxiliary_entity
            .is_some_and(|eye| eye.id() == main)
    });
    if main_eye && c.fixed_main_geometry(retained.subview_index) {
        return;
    }
    if let Some(pitch) = directional_texel_size(&view.clip_from_view, view.viewport) {
        let world_error = (pitch * f64::from(limit)) as f32;
        if world_error.is_finite() && world_error > 0. {
            choices.set_opaque_error(entity, world_error);
        }
    }
}

type ShadowCamera<'w> = (
    Entity,
    &'w ExtractedView,
    &'w ViewLightEntities,
    &'w ViewShadowBindings,
);

type MirrorCamera<'w> = (ShadowCamera<'w>, &'w PlanarWaterCapture);

fn linked_mirror_camera<'w>(
    world: &'w World,
    main: Entity,
    eye: Entity,
    mirrors: &mut QueryState<MirrorCamera<'static>, With<ExtractedCamera>>,
) -> Option<ShadowCamera<'w>> {
    let receiver = world.get::<PlanarWaterReceiver>(eye)?;
    // Emitted only for the current reciprocal link, target, and pose.
    world.get::<PlanarBinding>(eye)?;
    let (view, capture) = mirrors.single(world).ok()?;
    linked_mirror(main, receiver, capture, view.1.retained_view_entity).then_some(view)
}

fn scissored_mirror_c3(
    world: &World,
    mirror: ShadowCamera<'_>,
    sun: Entity,
) -> Option<(ShadowOverlayView, UVec4)> {
    let mut candidates = far_cascades(world, mirror, sun, 3..=3);
    let (entity, _, _) = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let view = ShadowOverlayView::current(world, entity)?;
    let rect = world
        .get_resource::<PlanarShadowFootprints>()?
        .scissor(entity, view.frame)?;
    Some((view, rect))
}

fn prepare_main_far(
    world: &mut World,
    cameras: &mut QueryState<ShadowCamera<'static>, With<ExtractedCamera>>,
) {
    world.resource_scope(|world, mut choices: Mut<StaticMeshShadowLods>| {
        let c = world.resource::<Candidates>();
        let Some((main, sun)) = c.camera_sun else {
            return;
        };
        if let Some(camera) = cameras
            .iter(world)
            .find(|(_, view, _, _)| owns_camera(view.retained_view_entity, main))
        {
            select_far_cascades(world, c, &mut choices, camera, sun, 2..=2);
        }
    });
}

fn prepare_far(
    world: &mut World,
    cameras: &mut QueryState<ShadowCamera<'static>, With<ExtractedCamera>>,
    mirrors: &mut QueryState<MirrorCamera<'static>, With<ExtractedCamera>>,
) {
    world.resource_scope(|world, mut choices: Mut<StaticMeshShadowLods>| {
        let c = world.resource::<Candidates>();
        let Some((main, sun)) = c.camera_sun else {
            return;
        };
        if c.assets.is_empty() && c.opaque_families.is_empty() {
            return;
        }
        let Some(main_view) = cameras
            .iter(world)
            .find(|(_, view, _, _)| owns_camera(view.retained_view_entity, main))
        else {
            return;
        };
        if let Some(mirror) = linked_mirror_camera(world, main, main_view.0, mirrors) {
            let first = if c.policy.far_cascade_lods
                || c.policy.far_opaque_error_texels.is_some()
                || !c.materials.is_empty()
            {
                2
            } else {
                3
            };
            select_far_cascades(world, c, &mut choices, mirror, sun, first..=3);
        }
    });
}

fn select_far_cascades(
    world: &World,
    c: &Candidates,
    choices: &mut StaticMeshShadowLods,
    camera: ShadowCamera<'_>,
    sun: Entity,
    indices: std::ops::RangeInclusive<u32>,
) {
    let meshes = world.resource::<RenderAssets<RenderMesh>>();
    let allocator = world.resource::<MeshAllocator>();
    let main_eye = c
        .camera_sun
        .is_some_and(|(main, _)| owns_camera(camera.1.retained_view_entity, main));
    for (view, cascade, texel) in far_cascades(world, camera, sun, indices) {
        // An empty current map explicitly leaves this eye's C2 on its source
        // meshes when the spatial selector owns the cut but Asset LOD is off.
        let select_asset_lods =
            c.policy.far_cascade_lods || (cascade == 3 && c.policy.c3_max_error_texels.is_some());
        let added = choices.add_view(view);
        if let Some(extracted) = world.get::<ExtractedView>(view) {
            set_opaque_error(c, choices, view, extracted);
        }
        if added && (select_asset_lods || !c.materials.is_empty()) {
            select_view(
                c,
                choices,
                view,
                CascadeLod {
                    texel,
                    error_texels: c.policy.error_texels(cascade),
                    source_material_lods: select_asset_lods,
                    opaque_casters: !main_eye || !c.fixed_main_geometry(cascade),
                },
                meshes,
                allocator,
            );
        }
    }
}

fn far_cascades<'w>(
    world: &'w World,
    (owner, camera, assigned, bindings): ShadowCamera<'w>,
    sun: Entity,
    indices: std::ops::RangeInclusive<u32>,
) -> impl Iterator<Item = (Entity, u32, f32)> + 'w {
    let camera_id = camera.retained_view_entity.main_entity.id();
    assigned.lights.iter().copied().filter_map(move |entity| {
        let LightEntity::Directional {
            light_entity,
            cascade_index,
        } = world.get::<LightEntity>(entity)?
        else {
            return None;
        };
        let retained = world.get::<ExtractedView>(entity)?.retained_view_entity;
        if !indices.contains(&retained.subview_index)
            || !owns_cascade(retained, camera_id, sun)
            || world.get::<MainEntity>(*light_entity)?.id() != sun
        {
            return None;
        }
        world.get::<NoIndirectDrawing>(entity)?;
        let view = ShadowOverlayView::current(world, entity)?;
        let light = world.get::<ExtractedDirectionalLight>(*light_entity)?;
        let cascade = light.cascades.get(&owner)?.get(*cascade_index)?;
        (view.stock_texture == bindings.directional_light_depth_texture.id()
            && view.clip_from_world == cascade.clip_from_world.to_cols_array().map(f32::to_bits)
            && cascade.texel_size.is_finite()
            && cascade.texel_size > 0.)
            .then_some((entity, retained.subview_index, cascade.texel_size))
    })
}

struct CascadeLod {
    texel: f32,
    error_texels: f32,
    source_material_lods: bool,
    opaque_casters: bool,
}

fn select_view(
    c: &Candidates,
    choices: &mut StaticMeshShadowLods,
    view: Entity,
    policy: CascadeLod,
    meshes: &RenderAssets<RenderMesh>,
    allocator: &MeshAllocator,
) {
    // Broad directional choices use the same proven coarser-only map for
    // every admitted view. Per-group refinement needs a separate proof.
    let capture_frame = c
        .capture_frame
        .filter(|_| choices.prepared_view() == Some(view));
    let mut attempted = 0;
    let mut admitted = 0;
    let CascadeLod {
        texel,
        error_texels,
        source_material_lods,
        opaque_casters,
    } = policy;
    let limit = f64::from(texel) * f64::from(error_texels);
    for (i, levels) in &c.assets {
        if opaque_casters && !c.materials.is_empty() && limit.is_finite() && limit > 0. {
            for (i, &(source, source_error)) in levels.iter().flatten().enumerate() {
                if !matches!(c.materials.get(&source), Some(TierShadowMaterial::Mask(_))) {
                    continue;
                }
                for &(target, target_error) in levels.iter().flatten().take(i) {
                    if c.materials.get(&target) != Some(&TierShadowMaterial::Opaque) {
                        continue;
                    }
                    let error = f64::from(source_error) + f64::from(target_error);
                    if choices.try_insert_opaque_caster(
                        view, source, target, limit, error, meshes, allocator,
                    ) {
                        break;
                    }
                }
            }
        }
        if !source_material_lods {
            continue;
        }
        let error = |id| {
            levels
                .iter()
                .flatten()
                .find(|(mesh, _)| *mesh == id)
                .unwrap()
                .1
        };
        select(levels, texel, error_texels, |source, target| {
            if !c.compatible_materials(source, target) {
                return false;
            }
            attempted += 1;
            let accepted = choices.try_insert(view, source, target, meshes, allocator);
            if accepted && opaque_casters {
                choices.set_generated_error(
                    view,
                    source,
                    target,
                    limit,
                    f64::from(error(source)) + f64::from(error(target)),
                );
            }
            admitted += usize::from(accepted);
            if accepted && let Some(frame) = capture_frame {
                info!(
                    "spawn capture shadow mesh_frame={frame} mesh={} cascade=3 source={} effective={} source_error_m={} target_error_m={} texel_m={texel}",
                    c.policy.mesh_ids[*i],
                    crate::geometry::handle_text(source),
                    crate::geometry::handle_text(target),
                    error(source),
                    error(target)
                );
            }
            accepted
        });
    }
    if let Some(frame) = c.capture_frame {
        info!(
            frame,
            ?view,
            attempted,
            admitted,
            "directional shadow coarse candidate map"
        );
    }
}

fn owns_camera(id: RetainedViewEntity, owner: Entity) -> bool {
    id.main_entity.id() == owner && id.auxiliary_entity.is_none() && id.subview_index == 0
}

fn linked_mirror(
    main: Entity,
    receiver: &PlanarWaterReceiver,
    mirror: &PlanarWaterCapture,
    view: RetainedViewEntity,
) -> bool {
    receiver.0 == mirror.0
        && receiver.0.eye == main
        && receiver.0.mirror != main
        && owns_camera(view, receiver.0.mirror)
}

fn owned_fourth_cascade(id: RetainedViewEntity, main: Entity, sun: Entity) -> bool {
    owns_cascade(id, main, sun) && id.subview_index == 3
}

fn owns_cascade(id: RetainedViewEntity, camera: Entity, sun: Entity) -> bool {
    id.main_entity.id() == sun && id.auxiliary_entity.map(|c| c.id()) == Some(camera)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directional_error_uses_the_actual_atlas_viewport_and_finer_axis() {
        let clip = Mat4::orthographic_rh(-512., 512., -256., 256., 1., 100.);
        let viewport = |width, height| UVec4::new(0, 0, width, height);
        assert_eq!(directional_texel_size(&clip, viewport(1024, 512)), Some(1.));
        assert_eq!(directional_texel_size(&clip, viewport(256, 256)), Some(2.));
        assert_eq!(directional_texel_size(&clip, viewport(0, 256)), None);
    }

    #[test]
    fn primary_c3_can_precede_queue_while_far_and_paired_consumers_stay_late() {
        #[derive(Resource, Default)]
        struct Order(Vec<&'static str>);
        let mark = |name: &'static str| move |mut order: ResMut<Order>| order.0.push(name);
        for before_queue in [false, true] {
            for far_views in [false, true] {
                let mut render = SubApp::new();
                render.add_schedule(Render::base_schedule());
                configure_lod_schedule(&mut render, before_queue);
                render.init_resource::<Order>().add_systems(
                    Render,
                    (
                        mark("primary").in_set(SelectPrimaryShadowLod),
                        mark("specialize").in_set(RenderSystems::Specialize),
                        mark("receiver").in_set(RenderSystems::PrepareViews),
                        mark("queue").in_set(RenderSystems::QueueMeshes),
                        mark("model").in_set(RenderSystems::PrepareBindGroups),
                        mark("paired")
                            .after(PrepareShadowLods)
                            .before(RenderSystems::Render),
                    ),
                );
                if far_views {
                    render.add_systems(Render, mark("far").in_set(SelectFarShadowLods));
                }
                render.world_mut().run_schedule(Render);
                let mut expected = if before_queue {
                    vec!["specialize", "primary", "receiver", "queue", "model"]
                } else {
                    vec!["specialize", "receiver", "queue", "model", "primary"]
                };
                if far_views {
                    expected.push("far");
                }
                expected.push("paired");
                assert_eq!(render.world().resource::<Order>().0, expected);
            }
        }
    }

    #[test]
    fn paired_selection_excludes_other_cascades_portal_camera_and_another_sun() {
        let mut world = World::new();
        let main = world.spawn_empty().id();
        let portal = world.spawn_empty().id();
        let sun = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let view = |light: Entity, camera: Entity, cascade| {
            bevy::render::view::RetainedViewEntity::new(light.into(), Some(camera.into()), cascade)
        };
        assert!(owned_fourth_cascade(view(sun, main, 3), main, sun));
        for unsupported in [
            view(sun, main, 2),
            view(sun, portal, 3),
            view(other, main, 3),
        ] {
            assert!(!owned_fourth_cascade(unsupported, main, sun));
        }
    }

    #[test]
    fn far_selection_requires_the_main_eyes_current_planar_link() {
        use bevy::pbr::{PlanarWaterLink, WaterEyeTarget};

        let mut world = World::new();
        let main = world.spawn_empty().id();
        let mirror = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let link = PlanarWaterLink {
            eye: main,
            mirror,
            eye_target: WaterEyeTarget::Window(other),
            mirror_target: AssetId::Uuid {
                uuid: bevy::asset::uuid::Uuid::from_u128(1),
            },
            plane_height: 0.,
            revision: 4,
        };
        let receiver = PlanarWaterReceiver(link);
        let view = RetainedViewEntity::new(mirror.into(), None, 0);
        assert!(linked_mirror(
            main,
            &receiver,
            &PlanarWaterCapture(link),
            view
        ));
        assert!(!linked_mirror(
            other,
            &receiver,
            &PlanarWaterCapture(link),
            view
        ));
        for capture in [
            PlanarWaterLink {
                revision: 3,
                ..link
            },
            PlanarWaterLink {
                mirror: other,
                ..link
            },
        ] {
            assert!(!linked_mirror(
                main,
                &receiver,
                &PlanarWaterCapture(capture),
                view
            ));
        }
        let auxiliary = RetainedViewEntity::new(mirror.into(), Some(main.into()), 0);
        assert!(!linked_mirror(
            main,
            &receiver,
            &PlanarWaterCapture(link),
            auxiliary
        ));
    }

    #[test]
    fn broad_shadow_map_keeps_the_source_if_no_ready_coarser_tier_fits() {
        let [coarse, mid, fine] = [1, 2, 3].map(|i| AssetId::Uuid {
            uuid: bevy::asset::uuid::Uuid::from_u128(i),
        });
        let levels = [Some((coarse, 1.5)), Some((mid, 0.4)), Some((fine, 0.))];
        select(&levels, 0.125, 0.5, |_, _| {
            panic!("a tight tolerance does not promote a ready finer source")
        });
        let mut accepted = Vec::new();
        select(&levels, 4., 0.5, |source, target| {
            assert_ne!(source, coarse);
            assert_ne!(target, fine);
            if target == coarse {
                return false;
            }
            accepted.push((source, target));
            true
        });
        assert_eq!(accepted, [(fine, mid)]);
    }

    #[test]
    fn selects_only_confirmed_coarser_prepared_levels_within_budget() {
        let [coarse, mid, fine] = [1, 2, 3].map(|i| AssetId::Uuid {
            uuid: bevy::asset::uuid::Uuid::from_u128(i),
        });
        let levels = [Some((coarse, 2.)), Some((mid, 1.)), Some((fine, 0.))];
        let mut attempts = Vec::new();
        select(&levels, 4., 0.5, |s, t| {
            attempts.push((s, t));
            t == mid
        });
        assert_eq!(attempts, [(fine, coarse), (fine, mid)]);
        attempts.clear();
        select(&[None, levels[1], levels[2]], 4., 0.5, |s, t| {
            attempts.push((s, t));
            true
        });
        assert_eq!(attempts, [(fine, mid)]);
        select(&[None, None, levels[2]], 4., 0.5, |_, _| {
            panic!("no alternate")
        });
    }
    #[test]
    fn reference_errors_add_at_the_actual_texel_boundary() {
        assert!(within_error(0.125, 0.375, 1., 0.5));
        assert!(!within_error(0.25, 0.375, 1., 0.5));
        for invalid in [0., -1., f32::NAN, f32::INFINITY] {
            assert!(!within_error(0., 0., invalid, 0.5));
        }
    }
}
