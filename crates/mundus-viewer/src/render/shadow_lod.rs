//! Optional rigid geometry selection for camera-owned far exterior sun cascades.
pub(crate) mod depth_probe;
mod tile_arena;
#[allow(dead_code, reason = "static receiver publication requires a certified overlay")]
mod tile_atlas;
#[allow(dead_code, reason = "static receiver publication requires a certified overlay")]
mod tile_atlas_gpu;
#[allow(dead_code, reason = "the tile producer consumes the live atlas after uploader warm-up")]
mod tile_coverage;
mod tile_draws;
pub(crate) mod tile_export;
mod tile_geometry;
mod tile_group_proofs;
mod tile_optics;
#[allow(dead_code, reason = "the raster producer consumes the acknowledged upload census")]
mod tile_pages;
#[allow(dead_code, reason = "the raster producer consumes the acknowledged upload census")]
#[allow(dead_code, reason = "the raster producer consumes prepared current caster generations")]
mod tile_payload;
mod tile_pipeline;
mod tile_producer;
mod tile_selected;
#[allow(dead_code, reason = "the complete live overlay owns receiver-table activation")]
mod tile_receiver;
pub(crate) mod tile_restore;
mod tile_runtime;
mod tile_timing;
mod tile_transfer;
#[allow(dead_code, reason = "the raster producer consumes the published caster arena")]
mod tile_upload;
use super::Surface;
use crate::{
    Pilot,
    config::StaticShadowLod,
    geometry::{MeshStream, RigidShadowLevels, shadow::PairedIndices},
    stream::Stream,
};
use bevy::{
    app::SubApp,
    ecs::query::QueryState,
    pbr::{
        ExtractedDirectionalLight, LightEntity, PlanarBinding, PlanarShadowFootprints,
        PlanarWaterCapture, PlanarWaterReceiver, ShadowOverlayView, ShadowView,
        StaticMeshShadowLods, StaticShadowCasterScales, ViewLightEntities, ViewShadowBindings,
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
    pbr::{PairedShadowCards, PairedShadowView, Shadow},
    platform::collections::{HashMap, HashSet},
    render::{
        render_phase::ViewBinnedRenderPhases,
        render_resource::{CachedRenderPipelineId, PipelineCache},
        renderer::RenderDevice,
    },
};
use std::{any::TypeId, sync::Arc};

#[derive(Resource)]
struct Candidates {
    policy: StaticShadowLod,
    camera_sun: Option<(Entity, Entity)>,
    room: Option<Entity>,
    assets: Vec<(usize, RigidShadowLevels)>,
    resident: Vec<ResidentAsset>,
    capture_frame: Option<u64>,
    paired: Option<PairedIndices>,
    paired_c2: HashMap<AssetId<Mesh>, Arc<[u32]>>,
    paired_c3: HashMap<AssetId<Mesh>, Arc<[u32]>>,
    paired_mirror_c3: HashMap<AssetId<Mesh>, Arc<[u32]>>,
    paired_certificates: HashMap<AssetId<Mesh>, Arc<[u32]>>,
    paired_gpu_bytes: u64,
}

#[derive(Default)]
struct ResidentAsset {
    slot: Option<usize>,
    levels: Vec<(usize, AssetId<Mesh>, f32)>,
}

#[derive(Default)]
struct PairedBins {
    sources: HashMap<AssetId<Mesh>, Arc<[u32]>>,
    replacements: HashMap<AssetId<Mesh>, AssetId<Mesh>>,
    pipelines: HashSet<CachedRenderPipelineId>,
}

#[derive(SystemSet, Debug, Hash, PartialEq, Eq, Clone)]
pub(super) struct PrepareShadowLods;

#[derive(SystemSet, Debug, Hash, PartialEq, Eq, Clone)]
struct SelectPrimaryShadowLod;

fn configure_lod_schedule(render: &mut SubApp, before_queue: bool) {
    // Far views, paired cards and diagnostics depend on late model and material preparation.
    render.configure_sets(
        Render,
        PrepareShadowLods
            .after(RenderSystems::Prepare)
            .before(RenderSystems::Render),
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

pub(crate) fn install(app: &mut App, policy: StaticShadowLod, terrain_omission: bool) {
    configure_lod_schedule(
        app.sub_app_mut(RenderApp),
        policy.primary_c3_lod_before_queue || policy.independent_resident_lods,
    );
    if terrain_omission {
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
    if policy.independent_resident_lods {
        if policy.retain_ready_tiers && policy.prefetch_gpu_bytes > 0 {
            app.sub_app_mut(RenderApp)
                .add_systems(ExtractSchedule, retain_used.before(extract));
        }
        app.sub_app_mut(RenderApp)
            .init_resource::<StaticShadowCasterScales>()
            .add_systems(Render, prepare_far.in_set(SelectPrimaryShadowLod));
    } else {
        app.sub_app_mut(RenderApp)
            .add_systems(Render, prepare.in_set(SelectPrimaryShadowLod));
    }
    if policy.far_cascade_lods && !policy.independent_resident_lods {
        app.sub_app_mut(RenderApp).add_systems(
            Render,
            prepare_far
                .in_set(PrepareShadowLods)
                .after(SelectPrimaryShadowLod),
        );
    }
    if policy.has_paired_mask() {
        app.sub_app_mut(RenderApp)
            .insert_resource(PairedShadowCards::new(policy.paired_mask_pipeline_at_draw))
            .add_systems(
                Render,
                prepare_paired
                    .after(PrepareShadowLods)
                    .before(RenderSystems::Render),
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
            assets: Vec::with_capacity(policy.mesh_ids.len()),
            resident: Vec::new(),
            policy,
            camera_sun: None,
            room: None,
            capture_frame: None,
            paired: None,
            paired_c2: HashMap::default(),
            paired_c3: HashMap::default(),
            paired_mirror_c3: HashMap::default(),
            paired_certificates: HashMap::default(),
            paired_gpu_bytes: 0,
        })
        .init_resource::<StaticMeshShadowLods>()
        .add_systems(ExtractSchedule, extract);
}

fn retain_used(
    mut main_world: ResMut<bevy::render::MainWorld>,
    candidates: Res<Candidates>,
    choices: Res<StaticMeshShadowLods>,
) {
    let owner = candidates.camera_sun.zip(candidates.room);
    let draws = candidates.resident.iter().filter_map(|asset| {
        let slot = asset.slot?;
        let &(level, id, _) = asset
            .levels
            .iter()
            .rev()
            .find(|(_, id, _)| choices.resident_was_drawn(*id))?;
        Some((slot, (level, id)))
    });
    main_world
        .resource_mut::<MeshStream>()
        .set_shadow_drawn_tiers(owner, draws);
}

fn extract(
    surface: Extract<Option<Res<Surface>>>,
    pilot: Extract<Res<Pilot>>,
    stream: Extract<Res<Stream>>,
    meshes: Extract<Res<MeshStream>>,
    capture: Extract<Option<Res<crate::spawn_capture::SpawnCapture>>>,
    mut candidates: ResMut<Candidates>,
) {
    let c = &mut *candidates;
    c.assets.clear();
    c.capture_frame = capture
        .as_ref()
        .and_then(|c| c.requested_frame())
        .filter(|&frame| frame == meshes.frame());
    c.camera_sun = surface
        .as_ref()
        .and_then(|s| Some((s.main_camera, stream.exterior_sun(&pilot.space)?)));
    c.paired = if c.camera_sun.is_some() && c.policy.paired_mask_indices.is_some() {
        meshes.paired_shadow_indices()
    } else {
        None
    };
    c.paired_c2.clear();
    c.paired_c3.clear();
    c.paired_mirror_c3.clear();
    c.paired_certificates.clear();
    c.paired_certificates
        .extend(meshes.paired_index_certificates());
    c.paired_gpu_bytes = meshes.paired_gpu_bytes();
    if c.policy.independent_resident_lods {
        c.room = c
            .camera_sun
            .and_then(|(eye, _)| stream.ready_shadow_room(&pilot.space, eye));
        c.resident
            .resize_with(c.policy.mesh_ids.len(), ResidentAsset::default);
        for (asset, id) in c.resident.iter_mut().zip(&c.policy.mesh_ids) {
            asset.slot = meshes.resident_shadow_levels(id, &mut asset.levels);
        }
    }
    if c.camera_sun.is_some() {
        c.paired_c2.extend(meshes.paired_c2_shadow_indices());
        c.paired_c3.extend(meshes.paired_c3_shadow_indices());
        c.paired_mirror_c3
            .extend(meshes.paired_mirror_c3_shadow_indices());
        c.assets.extend(
            c.policy
                .mesh_ids
                .iter()
                .enumerate()
                .filter_map(|(i, id)| Some((i, meshes.rigid_shadow_levels(id)?))),
        );
    }
}

fn stage_primary_cards(world: &World, c: &Candidates, cards: &mut PairedShadowCards) {
    let choices = world.resource::<StaticMeshShadowLods>();
    if let Some(frame) = c.capture_frame {
        info!(
            "c3_card_source frame={frame} owner={:?} view={:?} source_indices={:?}",
            c.camera_sun,
            choices.prepared_view(),
            c.paired
                .as_ref()
                .map(|(source, indices)| (source, indices.len()))
        );
    }
    let Some((source, indices)) = &c.paired else {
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
    if !paired_render_mesh(meshes.get(*source), indices.len()) {
        return;
    }
    let pipelines = phase.unbatchable_meshes.keys().filter_map(|(batch, bin)| {
        (bin.asset_id.type_id() == TypeId::of::<Mesh>()
            && choices.effective_candidate(bin.asset_id.typed::<Mesh>()) == *source)
            .then_some(batch.pipeline)
    });
    cards.prepare_primary(
        entity,
        *source,
        pipelines,
        world.resource::<PipelineCache>(),
    );
}

fn paired_render_mesh(mesh: Option<&RenderMesh>, index_count: usize) -> bool {
    mesh.is_some_and(|mesh| {
        !mesh.has_morph_targets()
            && !mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
            && !mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
            && mesh.layout.0.get_attribute_compression().is_empty()
            && matches!(mesh.buffer_info, bevy::render::mesh::RenderMeshBufferInfo::Indexed{count,index_format:bevy::render::render_resource::IndexFormat::Uint32} if u64::from(count)==index_count as u64*2)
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
            |id, source| {
                c.paired_certificates
                    .get(&id)
                    .is_some_and(|indices| Arc::ptr_eq(indices, source))
            },
            c.capture_frame,
        );
        stage_primary_cards(world, c, &mut cards);
        let assigned = (|| {
            let (main, sun) = c.camera_sun?;
            if c.paired_c2.is_empty() && c.paired_c3.is_empty() && c.paired_mirror_c3.is_empty() {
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
            let direct = far_cascades(world, camera, sun, 2..=3).map(|(view, _)| (view, false));
            for (entity, mirror) in direct.chain(mirror_c3.map(|(view, _)| (view.view, true))) {
                let Some(view) = world.get::<ExtractedView>(entity) else {
                    continue;
                };
                let cascade = view.retained_view_entity.subview_index;
                let (slot, indices) = if mirror {
                    (2, &c.paired_mirror_c3)
                } else if cascade == 2 {
                    (0, &c.paired_c2)
                } else if lods.prepared_view() == Some(entity) {
                    (1, &c.paired_c3)
                } else {
                    continue;
                };
                if indices.is_empty()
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
                    if Some(id) == legacy {
                        continue;
                    }
                    let Some(indices) = indices.get(&id) else {
                        continue;
                    };
                    if !bins.sources.contains_key(&id) {
                        if !paired_render_mesh(meshes.get(id), indices.len())
                            || allocator.mesh_vertex_slice(&id).is_none()
                            || allocator.mesh_index_slice(&id).is_none()
                        {
                            continue;
                        }
                        bins.sources.insert(id, indices.clone());
                    }
                    bins.pipelines.insert(batch.pipeline);
                }
                prepared[slot] = Some(entity);
            }
        }
        cards.prepare_cascades(
            c.paired.as_ref(),
            core::array::from_fn(|slot| {
                Some(PairedShadowView {
                    entity: prepared[slot]?,
                    sources: &bins[slot].sources,
                    pipelines: &bins[slot].pipelines,
                })
            }),
            (
                world.resource::<PipelineCache>(),
                world.resource::<RenderDevice>(),
            ),
            c.paired_gpu_bytes,
        );
    });
}

fn report_paired(c: Res<PairedShadowCards>) {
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

// The target error is measured against the authored reference. A low sun magnifies
// a vertical error on level receivers. The group scale also bounds nonuniform poses.
fn choose_resident(
    levels: &[(usize, AssetId<Mesh>, f32)],
    source: AssetId<Mesh>,
    texel: f32,
    elevation: f32,
    budget: f32,
    scale: f64,
    mut ready: impl FnMut(AssetId<Mesh>) -> bool,
) -> Option<AssetId<Mesh>> {
    if !texel.is_finite()
        || texel <= 0.
        || !elevation.is_finite()
        || !scale.is_finite()
        || scale <= 0.
    {
        return None;
    }
    let limit = f64::from(texel) * f64::from(elevation.clamp(0., 1.)) * f64::from(budget);
    let fits = |error: f32| error.is_finite() && error >= 0. && f64::from(error) * scale <= limit;
    // If every resident tier exceeds the requested tolerance, use the finest
    // compatible resident tier through the same draw path.
    let preferred = levels
        .iter()
        .filter(|(_, _, error)| fits(*error))
        .chain(levels.iter().rev().filter(|(_, _, error)| !fits(*error)));
    for &(_, target, _) in preferred {
        if target == source || ready(target) {
            return Some(target);
        }
    }
    None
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
    choices.begin(frame.0, None);
    let Some((main, sun)) = c.camera_sun else {
        return;
    };
    if c.assets.is_empty() && c.resident.is_empty() {
        return;
    }
    let Some((owner, _, assigned)) = cameras.iter().find(|(_, id, _)| id.id() == main) else {
        return;
    };
    for &entity in &assigned.lights {
        let Ok((
            LightEntity::Directional {
                light_entity,
                cascade_index: 3,
            },
            view,
        )) = views.get(entity)
        else {
            continue;
        };
        if !owned_fourth_cascade(view.retained_view_entity, main, sun) {
            continue;
        }
        let Some(texel) = lights
            .get(*light_entity)
            .ok()
            .and_then(|light| light.cascades.get(&owner)?.get(3))
            .map(|cascade| cascade.texel_size)
        else {
            continue;
        };
        choices.begin(frame.0, Some(entity));
        select_view(
            &c,
            &mut choices,
            entity,
            texel,
            1.,
            None,
            &meshes,
            &allocator,
        );
        break;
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
    let (entity, _) = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let view = ShadowOverlayView::current(world, entity)?;
    let rect = world
        .get_resource::<PlanarShadowFootprints>()?
        .scissor(entity, view.frame)?;
    Some((view, rect))
}

fn prepare_far(
    world: &mut World,
    cameras: &mut QueryState<ShadowCamera<'static>, With<ExtractedCamera>>,
    mirrors: &mut QueryState<MirrorCamera<'static>, With<ExtractedCamera>>,
) {
    world.resource_scope(|world, mut choices: Mut<StaticMeshShadowLods>| {
        let c = world.resource::<Candidates>();
        let independent = c.policy.independent_resident_lods;
        let frame = world.resource::<bevy::diagnostic::FrameCount>().0;
        if independent {
            choices.begin(frame, None);
        }
        let Some((main, sun)) = c.camera_sun else {
            return;
        };
        if c.assets.is_empty() && c.resident.is_empty() {
            return;
        }
        let Some(main_view) = cameras
            .iter(world)
            .find(|(_, view, _, _)| owns_camera(view.retained_view_entity, main))
        else {
            return;
        };
        let mirror = if independent {
            mirrors
                .single(world)
                .ok()
                .map(|(camera, _)| camera)
                .filter(|mirror| bevy::pbr::linked_planar_camera(world, main_view.0, mirror.0))
        } else {
            linked_mirror_camera(world, main, main_view.0, mirrors)
        };
        let meshes = world.resource::<RenderAssets<RenderMesh>>();
        let allocator = world.resource::<MeshAllocator>();
        let select = |choices: &mut StaticMeshShadowLods, view, texel, primary| {
            let Some(LightEntity::Directional {
                light_entity,
                cascade_index,
            }) = world.get::<LightEntity>(view)
            else {
                return;
            };
            let Some(light) = world.get::<ExtractedDirectionalLight>(*light_entity) else {
                return;
            };
            if independent
                && (!light.shadow_maps_enabled
                    || world.get::<OcclusionCulling>(view).is_some()
                    || !ShadowOverlayView::current(world, view).is_some_and(|current| {
                        current.frame == frame
                            && current.retained.subview_index as usize == *cascade_index
                    }))
            {
                return;
            }
            if primary {
                choices.begin(frame, Some(view));
            } else if !choices.add_view(view) {
                return;
            }
            select_view(
                c,
                choices,
                view,
                texel,
                (light.transform.rotation() * Vec3::NEG_Z).y.abs(),
                world.get_resource::<StaticShadowCasterScales>(),
                meshes,
                allocator,
            );
        };
        if independent {
            let mut primary = far_cascades(world, main_view, sun, 3..=3);
            if let Some((view, texel)) = primary.next()
                && primary.next().is_none()
            {
                select(&mut choices, view, texel, true);
            }
        }
        for (camera, indices) in [(Some(main_view), 2..=2), (mirror, 2..=3)] {
            let Some(camera) = camera else {
                continue;
            };
            for (view, texel) in far_cascades(world, camera, sun, indices) {
                select(&mut choices, view, texel, false);
            }
        }
    });
}

fn far_cascades<'w>(
    world: &'w World,
    (owner, camera, assigned, bindings): ShadowCamera<'w>,
    sun: Entity,
    indices: std::ops::RangeInclusive<u32>,
) -> impl Iterator<Item = (Entity, f32)> + 'w {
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
            .then_some((entity, cascade.texel_size))
    })
}

fn select_view(
    c: &Candidates,
    choices: &mut StaticMeshShadowLods,
    view: Entity,
    texel: f32,
    elevation: f32,
    scales: Option<&StaticShadowCasterScales>,
    meshes: &RenderAssets<RenderMesh>,
    allocator: &MeshAllocator,
) {
    if c.policy.independent_resident_lods {
        if let Some(scales) = scales {
            for asset in &c.resident {
                // A visual/source rebind may move groups between handles of the
                // same authored family. Its physical scale bound stays the same.
                let scale = asset
                    .levels
                    .iter()
                    .filter_map(|(_, id, _)| scales.get(*id))
                    .fold(0.0, f64::max);
                for &(_, source, _) in &asset.levels {
                    if scales.get(source).is_some()
                        && StaticMeshShadowLods::resident_geometry_ready(source, meshes, allocator)
                    {
                        let chosen = choose_resident(
                            &asset.levels,
                            source,
                            texel,
                            elevation,
                            c.policy.max_error_texels,
                            scale,
                            |target| {
                                choices.try_insert_resident(view, source, target, meshes, allocator)
                            },
                        );
                        if c.policy.retain_ready_tiers
                            && c.policy.prefetch_gpu_bytes > 0
                            && let Some(target) = chosen
                        {
                            choices.watch_resident_use(target);
                        }
                    }
                }
            }
        }
        return;
    }
    let capture_frame = c
        .capture_frame
        .filter(|_| choices.prepared_view() == Some(view));
    for (i, levels) in &c.assets {
        select(
            levels,
            texel,
            c.policy.max_error_texels,
            |source, target| {
                let accepted = choices.try_insert(view, source, target, meshes, allocator);
                if accepted && let Some(frame) = capture_frame {
                    let error = |id| {
                        levels
                            .iter()
                            .flatten()
                            .find(|(mesh, _)| *mesh == id)
                            .unwrap()
                            .1
                    };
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
            },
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
                    render.add_systems(
                        Render,
                        mark("far")
                            .in_set(PrepareShadowLods)
                            .after(SelectPrimaryShadowLod),
                    );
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
    fn independent_shadow_chooses_finer_at_low_sun_and_survives_a_missing_tier() {
        let [coarse, mid, fine] = [1, 2, 3].map(|i| AssetId::Uuid {
            uuid: bevy::asset::uuid::Uuid::from_u128(i),
        });
        let levels = [(2, coarse, 1.5), (1, mid, 0.4), (0, fine, 0.)];
        let choose = |source, elevation, scale, missing| {
            choose_resident(&levels, source, 4., elevation, 0.5, scale, |id| {
                Some(id) != missing
            })
        };
        for source in [fine, mid, coarse] {
            assert_eq!(choose(source, 1., 1., None), Some(coarse));
            assert_eq!(choose(source, 0.25, 1., None), Some(mid));
            assert_eq!(choose(source, 0.087, 1., None), Some(fine));
        }
        assert_eq!(choose(coarse, 0.25, 2., None), Some(fine));
        assert_eq!(choose(coarse, 0.087, 1., Some(fine)), Some(mid));
        assert_eq!(choose(fine, 1., 1., Some(coarse)), Some(mid));
        assert_eq!(choose(coarse, 1., f64::INFINITY, None), None);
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
