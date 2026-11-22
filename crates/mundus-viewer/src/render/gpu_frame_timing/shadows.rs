//! Prepared direct static mesh workload. A phase membership is counted once per
//! shadow view. These are indexed triangle inputs, before clipping or rasterization.
use super::{Timing, timeline::Frame};
use crate::{geometry::handle_text, render::Surface};
use bevy::{
    ecs::system::SystemParam,
    pbr::{
        ExtractedDirectionalLight, LightEntity, PendingShadowQueues, PreparedMaterial,
        PrepassViewBindGroup, PreprocessBindGroups, PreprocessPipelines, RenderMaterialInstances,
        RenderMeshInstances, Shadow, ShadowMaskBypass, ShadowView, StaticMeshInstanceBuffers,
        StaticMeshShadowLods, ViewLightEntities,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        batching::gpu_preprocessing::GpuPreprocessingSupport,
        erased_render_asset::ErasedRenderAssets,
        material_bind_groups::MaterialBindGroupAllocators,
        mesh::{RenderMesh, RenderMeshBufferInfo, allocator::MeshAllocator},
        occlusion_culling::OcclusionCulling,
        render_asset::RenderAssets,
        render_phase::ViewBinnedRenderPhases,
        render_resource::{PipelineCache, PrimitiveTopology},
        sync_world::MainEntity,
        view::{ExtractedView, NoIndirectDrawing, RetainedViewEntity, ViewUniformOffset},
    },
};
use std::{
    collections::BTreeMap,
    io::{self, Write},
};

pub(super) const CADENCE: u64 = 8;
const MAX_VIEWS: usize = 32;
const MAX_MESH_ROWS: usize = 512;

pub(super) const HEADER: &str = "flight_row,record_type,view_kind,camera,light_kind,light,subview,shadow_view,texel_size,far_bound,direct,occlusion,phase_present,pending_entities,batchable_bins,multidraw_sets,nonmesh_bins,mesh_handle,queued,ready_static,instances,indexed_triangles,unready_static,unsupported_static,other_unbatchable,omitted_mesh_bins,omitted_views,effective_mesh_handle,source_indexed_triangles,replaced_static,replaced_instances,standard_mask_instances,standard_mask_indexed_triangles,mask_bypass,outside_receiver_groups,outside_receiver_instances,outside_receiver_triangles,receiver_tested_groups,receiver_test_cpu_ns,receiver_filtered_groups";

#[derive(Resource, Default)]
struct CameraRoles {
    active: Option<(Entity, Entity)>,
}

pub(super) fn install(app: &mut App, mask_bypass_cascade: Option<u32>) {
    if let Some(cascade) = mask_bypass_cascade {
        app.sub_app_mut(RenderApp)
            .init_resource::<ShadowMaskBypass>()
            .add_systems(
                ExtractSchedule,
                move |surface: Extract<Option<Res<Surface>>>,
                      pilot: Extract<Res<crate::Pilot>>,
                      stream: Extract<Res<crate::stream::Stream>>,
                      mut bypass: ResMut<ShadowMaskBypass>| {
                    bypass.view = surface.as_ref().and_then(|s| {
                        Some(RetainedViewEntity::new(
                            stream.exterior_sun(&pilot.space)?.into(),
                            Some(s.main_camera.into()),
                            cascade,
                        ))
                    });
                },
            );
    }
    app.sub_app_mut(RenderApp)
        .init_resource::<CameraRoles>()
        .add_systems(ExtractSchedule, extract_cameras)
        .add_systems(
            Render,
            observe
                .after(crate::render::shadow_lod::PrepareShadowLods)
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        );
}

fn extract_cameras(surface: Extract<Option<Res<Surface>>>, mut roles: ResMut<CameraRoles>) {
    roles.active = surface.as_ref().map(|s| (s.main_camera, s.portal_camera));
}

#[derive(Default, Clone, Copy)]
struct Counts {
    ready: u64,
    instances: u64,
    triangles: u64,
    source_triangles: u64,
    replaced: u64,
    replaced_instances: u64,
    mask_instances: u64,
    mask_triangles: u64,
    unready: u64,
    unsupported: u64,
    other: u64,
    outside_groups: u64,
    outside_instances: u64,
    outside_triangles: u64,
}

impl Counts {
    fn add(&mut self, rhs: Self) {
        self.ready += rhs.ready;
        self.instances += rhs.instances;
        self.triangles += rhs.triangles;
        self.source_triangles += rhs.source_triangles;
        self.replaced += rhs.replaced;
        self.replaced_instances += rhs.replaced_instances;
        self.mask_instances += rhs.mask_instances;
        self.mask_triangles += rhs.mask_triangles;
        self.unready += rhs.unready;
        self.unsupported += rhs.unsupported;
        self.other += rhs.other;
        self.outside_groups += rhs.outside_groups;
        self.outside_instances += rhs.outside_instances;
        self.outside_triangles += rhs.outside_triangles;
    }
}

struct ViewSample {
    footprint: Option<(u32, std::time::Duration, u32)>,
    role: &'static str,
    camera: Option<Entity>,
    kind: &'static str,
    light: Entity,
    subview: u32,
    shadow: Entity,
    mask_bypass: bool,
    texel_size: Option<f32>,
    far_bound: Option<f32>,
    direct: bool,
    occlusion: bool,
    phase_present: bool,
    pending: Option<usize>,
    batchable_bins: usize,
    multidraw_sets: usize,
    nonmesh_bins: usize,
    totals: Counts,
    meshes: BTreeMap<(AssetId<Mesh>, Option<AssetId<Mesh>>), Counts>,
    omitted_mesh_bins: usize,
}

#[derive(Default)]
pub(super) struct Sample {
    views: Vec<ViewSample>,
    omitted_views: usize,
}

#[derive(SystemParam)]
struct Phases<'w> {
    footprint: Option<Res<'w, super::c3_reuse::FootprintSample>>,
    phases: Res<'w, ViewBinnedRenderPhases<Shadow>>,
    pending: Res<'w, PendingShadowQueues>,
    buffers: Res<'w, StaticMeshInstanceBuffers>,
    meshes: Res<'w, RenderAssets<RenderMesh>>,
    instances: Res<'w, RenderMeshInstances>,
    pipelines: Res<'w, PipelineCache>,
    allocator: Res<'w, MeshAllocator>,
    shadow_lods: Option<Res<'w, StaticMeshShadowLods>>,
    mask_bypass: Option<Res<'w, ShadowMaskBypass>>,
    preprocessing: Option<Res<'w, PreprocessPipelines>>,
    support: Res<'w, GpuPreprocessingSupport>,
    prepass: Res<'w, PrepassViewBindGroup>,
    materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    material_instances: Res<'w, RenderMaterialInstances>,
    material_groups: Res<'w, MaterialBindGroupAllocators>,
}

impl Phases<'_> {
    // The depth-only opaque command binds an empty group. The material prepass
    // must be able to bind the current material even if its bin survived a reload.
    // Returns whether the prepared draw uses a StandardMaterial mask.
    fn ready_mask(&self, entity: MainEntity, expected: Option<u32>) -> Option<bool> {
        let Some(expected) = expected else {
            // StandardMaterial uses its own prepass shader, including in the bypass.
            return Some(false);
        };
        let instance = self.material_instances.instances.get(&entity)?;
        let material = self.materials.get(instance.asset_id)?;
        let ready = material.binding.group.0 == expected
            && self
                .material_groups
                .get(&instance.asset_id.type_id())
                .and_then(|allocator| allocator.get(material.binding.group))
                .is_some_and(|group| group.bind_group().is_some());
        ready.then(|| {
            ShadowMaskBypass::eligible_material(
                instance.asset_id.type_id(),
                material.properties.alpha_mode,
            )
        })
    }
}

type ShadowSubview = (
    Entity,
    &'static LightEntity,
    &'static ExtractedView,
    Has<NoIndirectDrawing>,
    Has<OcclusionCulling>,
    Has<PreprocessBindGroups>,
    Has<ViewUniformOffset>,
);

fn observe(
    mut timing: ResMut<Timing>,
    roles: Res<CameraRoles>,
    views: Query<ShadowSubview, With<ShadowView>>,
    cameras: Query<(Entity, &MainEntity, &ViewLightEntities)>,
    lights: Query<&ExtractedDirectionalLight>,
    phases: Phases,
    mut snapshot: Option<ResMut<crate::render::shadow_lod::depth_probe::witnesses::Snapshot>>,
) {
    let Some(frame) = timing
        .timeline
        .frame
        .as_mut()
        .filter(|f| f.first_return || f.row().is_multiple_of(CADENCE))
    else {
        return;
    };
    let mut sample = Sample::default();
    let mut mesh_slots = MAX_MESH_ROWS;
    // DrawMesh rejects every item in a cold GPU preprocessing view. Resolve its
    // shared pipeline gate once per sample and its view-specific gate once per view.
    let preprocessing_ready = phases.preprocessing.as_ref().is_none_or(|preprocess| {
        preprocess.pipelines_are_loaded(&phases.pipelines, &phases.support)
    });
    for (shadow, kind, view, direct, occlusion, has_preprocess_groups, has_view_uniform) in &views {
        let view_ready = has_view_uniform
            && phases.prepass.no_motion_vectors.is_some()
            && preprocessing_ready
            && (phases.preprocessing.is_none() || has_preprocess_groups);
        let id = view.retained_view_entity;
        let camera = id.auxiliary_entity.map(|entity| entity.id());
        let role = match (camera, roles.active) {
            (None, _) => "shared",
            (Some(e), Some((main, _))) if e == main => "main",
            (Some(e), Some((_, portal))) if e == portal => "portal",
            _ => "other",
        };
        let (kind, texel_size, far_bound, fixed_filter) = match kind {
            LightEntity::Directional {
                light_entity,
                cascade_index,
            } => {
                // Use the camera render entity that owns this view: the light's
                // actual cascade map is keyed by that entity, not the main ID.
                let Some((owner, _, _)) = cameras.iter().find(|(_, main, assigned)| {
                    Some(main.id()) == camera && assigned.lights.contains(&shadow)
                }) else {
                    continue;
                };
                let light = lights.get(*light_entity).ok();
                (
                    "directional",
                    light
                        .and_then(|l| l.cascades.get(&owner)?.get(*cascade_index))
                        .map(|c| c.texel_size),
                    light
                        .and_then(|l| l.cascade_shadow_config.bounds.get(*cascade_index))
                        .copied(),
                    light.is_some_and(|l| l.soft_shadow_size.is_none()),
                )
            }
            LightEntity::Point { .. } => ("point", None, None, false),
            LightEntity::Spot { .. } => ("spot", None, None, false),
        };
        if sample.views.len() >= MAX_VIEWS {
            sample.omitted_views += 1;
            continue;
        }
        let phase = phases.phases.get(&id);
        let footprint = phases.footprint.as_ref().filter(|f| {
            f.view == Some(id) && direct && !occlusion && phase.is_some() && fixed_filter
        });
        let mut row = ViewSample {
            footprint: footprint.map(|f| (f.tested, f.cpu, f.filtered)),
            role,
            camera,
            kind,
            light: id.main_entity.id(),
            subview: id.subview_index,
            shadow,
            mask_bypass: kind == "directional"
                && phases.mask_bypass.as_ref().and_then(|b| b.view) == Some(id),
            texel_size,
            far_bound,
            direct,
            occlusion,
            phase_present: phase.is_some(),
            pending: phases.pending.get(&id).map(|q| q.current_frame.len()),
            batchable_bins: 0,
            multidraw_sets: 0,
            nonmesh_bins: 0,
            totals: Counts::default(),
            meshes: BTreeMap::new(),
            omitted_mesh_bins: 0,
        };
        let mut witness = snapshot.as_mut().filter(|s| s.active(frame.row(), id));
        let mut members_at_checkpoint = Vec::new();
        let mut direct_batches = [0u64; 2];
        if let Some(phase) = phase {
            if let Some(proof) = &witness {
                for ((batch, bin), group) in &phase.batchable_meshes {
                    let source = bin.asset_id.typed::<Mesh>();
                    let undeformed = phases.meshes.get(source).is_some_and(|m| {
                        !m.has_morph_targets()
                            && !m.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
                            && !m.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
                    });
                    for &entity in group.entities().keys() {
                        members_at_checkpoint.push(
                            proof.batch_member(
                                entity.id(),
                                source,
                                phases
                                    .material_instances
                                    .instances
                                    .get(&entity)
                                    .map(|m| m.asset_id),
                                undeformed
                                    && phases.instances.mesh_asset_id(entity) == Some(source),
                                phases.ready_mask(entity, batch.material_bind_group_index),
                            ),
                        );
                    }
                }
                phase.visit_direct_batches_while(|_, _, batch| {
                    direct_batches[0] += 1;
                    direct_batches[1] +=
                        u64::from(batch.instance_range.end - batch.instance_range.start);
                    true
                });
            }
            row.batchable_bins = phase.batchable_meshes.len();
            row.multidraw_sets = phase.multidrawable_meshes.len();
            row.nonmesh_bins = phase.non_mesh_items.len();
            for ((batch, bin), members) in &phase.unbatchable_meshes {
                // ShadowBinKey is authored from the physical RenderMeshInstances mesh.
                let mesh = bin.asset_id.typed::<Mesh>();
                let render_mesh = phases.meshes.get(mesh);
                let triangles = render_mesh.and_then(|m| match m.buffer_info {
                    RenderMeshBufferInfo::Indexed { count, .. }
                        if m.primitive_topology() == PrimitiveTopology::TriangleList =>
                    {
                        Some(u64::from(count / 3))
                    }
                    _ => None,
                });
                let inputs_ready = view_ready
                    && phases
                        .pipelines
                        .get_render_pipeline(batch.pipeline)
                        .is_some()
                    && phases.allocator.mesh_slabs(&mesh) == Some(batch.slabs)
                    && phases.allocator.mesh_vertex_slice(&mesh).is_some()
                    && phases.allocator.mesh_index_slice(&mesh).is_some();
                let mut bin_counts = Counts::default();
                let mut replaced_counts = Counts::default();
                let mut target = None;
                for &entity in members.entities.keys() {
                    if let Some(instances) = phases.buffers.instance_count(entity, mesh) {
                        if render_mesh.is_none()
                            || phases
                                .instances
                                .render_mesh_queue_data(entity)
                                .is_none_or(|input| {
                                    input.mesh_asset_id() != mesh
                                        || input.current_uniform_index.0 == u32::MAX
                                })
                        {
                            bin_counts.unready += 1;
                        } else if !direct || occlusion || triangles.is_none() {
                            bin_counts.unsupported += 1;
                        } else if inputs_ready
                            && let (Some(triangles), Some(masked)) = (
                                triangles,
                                phases.ready_mask(entity, batch.material_bind_group_index),
                            )
                        {
                            let n = u64::from(instances);
                            let alternate = phases.shadow_lods.as_ref().and_then(|lods| {
                                lods.replacement(
                                    shadow,
                                    mesh,
                                    &phases.material_instances,
                                    entity,
                                    &phases.meshes,
                                    &phases.allocator,
                                )
                            });
                            if let Some(proof) = &witness {
                                members_at_checkpoint.push(proof.member(
                                    "rigid",
                                    entity.id(),
                                    mesh,
                                    alternate.as_ref().map_or(mesh, |g| g.id),
                                    instances,
                                    masked,
                                ));
                            }
                            let (counts, effective_triangles) = if let Some(geometry) = alternate {
                                target = Some(geometry.id);
                                replaced_counts.replaced += 1;
                                replaced_counts.replaced_instances += n;
                                (&mut replaced_counts, geometry.indexed_triangles())
                            } else {
                                (&mut bin_counts, triangles)
                            };
                            counts.ready += 1;
                            counts.instances += n;
                            counts.triangles += n * effective_triangles;
                            counts.source_triangles += n * triangles;
                            if footprint.is_some_and(|f| f.outside.contains(&entity.id())) {
                                counts.outside_groups += 1;
                                counts.outside_instances += n;
                                counts.outside_triangles += n * effective_triangles;
                            }
                            if masked {
                                counts.mask_instances += n;
                                counts.mask_triangles += n * effective_triangles;
                            }
                        } else {
                            bin_counts.unready += 1;
                        }
                    } else if phases.buffers.contains_group(entity) {
                        bin_counts.unready += 1;
                    } else {
                        bin_counts.other += 1;
                    }
                }
                for (effective, counts) in [(None, bin_counts), (target, replaced_counts)] {
                    if counts.ready + counts.unready + counts.unsupported + counts.other == 0 {
                        continue;
                    }
                    row.totals.add(counts);
                    let key = (mesh, effective);
                    if let Some(total) = row.meshes.get_mut(&key) {
                        total.add(counts);
                    } else if mesh_slots > 0 {
                        mesh_slots -= 1;
                        row.meshes.insert(key, counts);
                    } else {
                        row.omitted_mesh_bins += 1;
                    }
                }
            }
        }
        if let Some(proof) = &mut witness {
            proof.save(frame.row(), members_at_checkpoint, direct_batches);
        }
        sample.views.push(row);
    }
    frame.shadows = Some(Box::new(sample));
}

pub(super) fn write(frame: &Frame, out: &mut impl Write) -> io::Result<()> {
    let row = frame.row();
    if !frame.extracted() || (!frame.first_return && !row.is_multiple_of(CADENCE)) {
        return Ok(());
    }
    let Some(sample) = &frame.shadows else {
        return record(out, row, "unobserved", None, None, None, None);
    };
    record(
        out,
        row,
        "sample",
        None,
        None,
        None,
        Some(sample.omitted_views),
    )?;
    for view in &sample.views {
        record(out, row, "view", Some(view), None, Some(view.totals), None)?;
        for (&mesh, &counts) in &view.meshes {
            record(out, row, "mesh", Some(view), Some(mesh), Some(counts), None)?;
        }
    }
    Ok(())
}

fn opt<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(String::new, |v| v.to_string())
}

fn record(
    out: &mut impl Write,
    row: u64,
    kind: &str,
    view: Option<&ViewSample>,
    mesh: Option<(AssetId<Mesh>, Option<AssetId<Mesh>>)>,
    counts: Option<Counts>,
    omitted: Option<usize>,
) -> io::Result<()> {
    // Formatting runs solely on the bounded timing writer thread.
    let fields = [
        row.to_string(),
        kind.to_owned(),
        opt(view.map(|v| v.role)),
        opt(view.and_then(|v| v.camera).map(Entity::to_bits)),
        opt(view.map(|v| v.kind)),
        opt(view.map(|v| v.light.to_bits())),
        opt(view.map(|v| v.subview)),
        opt(view.map(|v| v.shadow.to_bits())),
        opt(view.and_then(|v| v.texel_size)),
        opt(view.and_then(|v| v.far_bound)),
        opt(view.map(|v| v.direct)),
        opt(view.map(|v| v.occlusion)),
        opt(view.map(|v| v.phase_present)),
        opt(view.and_then(|v| v.pending)),
        opt(view.map(|v| v.batchable_bins)),
        opt(view.map(|v| v.multidraw_sets)),
        opt(view.map(|v| v.nonmesh_bins)),
        mesh.map_or_else(String::new, |(id, _)| handle_text(id)),
        opt(counts.map(|c| c.ready + c.unready + c.unsupported + c.other)),
        opt(counts.map(|c| c.ready)),
        opt(counts.map(|c| c.instances)),
        opt(counts.map(|c| c.triangles)),
        opt(counts.map(|c| c.unready)),
        opt(counts.map(|c| c.unsupported)),
        opt(counts.map(|c| c.other)),
        opt(view.filter(|_| mesh.is_none()).map(|v| v.omitted_mesh_bins)),
        opt(omitted),
        mesh.filter(|_| counts.is_some_and(|c| c.ready > 0))
            .map_or_else(String::new, |(source, target)| {
                handle_text(target.unwrap_or(source))
            }),
        opt(counts.map(|c| c.source_triangles)),
        opt(counts.map(|c| c.replaced)),
        opt(counts.map(|c| c.replaced_instances)),
        opt(counts.map(|c| c.mask_instances)),
        opt(counts.map(|c| c.mask_triangles)),
        opt(view.map(|v| v.mask_bypass)),
        opt(counts
            .filter(|_| view.and_then(|v| v.footprint).is_some())
            .map(|c| c.outside_groups)),
        opt(counts
            .filter(|_| view.and_then(|v| v.footprint).is_some())
            .map(|c| c.outside_instances)),
        opt(counts
            .filter(|_| view.and_then(|v| v.footprint).is_some())
            .map(|c| c.outside_triangles)),
        opt(view
            .filter(|_| mesh.is_none())
            .and_then(|v| v.footprint)
            .map(|(count, _, _)| count)),
        opt(view
            .filter(|_| mesh.is_none())
            .and_then(|v| v.footprint)
            .map(|(_, cpu, _)| cpu.as_nanos())),
        opt(view
            .filter(|_| mesh.is_none())
            .and_then(|v| v.footprint)
            .map(|(_, _, n)| n)),
    ];
    writeln!(out, "{}", fields.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::gpu_frame_timing::timeline::{Clock, RenderTimeline, Snapshot};
    use std::sync::{Arc, atomic::AtomicU64};

    #[test]
    fn shadow_mask_bypass_preserves_other_alpha_modes_and_custom_materials() {
        use std::any::TypeId;
        let standard = TypeId::of::<StandardMaterial>();
        assert!(ShadowMaskBypass::eligible_material(
            standard,
            AlphaMode::Mask(0.45)
        ));
        assert!(!ShadowMaskBypass::eligible_material(
            TypeId::of::<crate::render::Aperture>(),
            AlphaMode::Mask(0.45)
        ));
        for alpha in [
            AlphaMode::Opaque,
            AlphaMode::Blend,
            AlphaMode::AlphaToCoverage,
            AlphaMode::Premultiplied,
            AlphaMode::Add,
            AlphaMode::Multiply,
        ] {
            assert!(!ShadowMaskBypass::eligible_material(standard, alpha));
        }
    }

    #[test]
    fn shadow_mask_bypass_respecializes_old_and_new_owners_only_on_change() {
        use bevy::{
            pbr::{LightKeyCache, check_views_lights_need_specialization},
            render::camera::DirtySpecializations,
        };
        let mut app = App::new();
        app.init_resource::<LightKeyCache>()
            .init_resource::<DirtySpecializations>()
            .init_resource::<ViewBinnedRenderPhases<Shadow>>()
            .add_systems(Update, check_views_lights_need_specialization);
        let sun = app.world_mut().spawn_empty().id().into();
        let mut target =
            || RetainedViewEntity::new(sun, Some(app.world_mut().spawn_empty().id().into()), 3);
        let first = target();
        let second = target();
        for (view, expected) in [
            (Some(first), vec![first]),
            (Some(first), vec![]),
            (Some(second), vec![first, second]),
            (None, vec![second]),
        ] {
            app.world_mut()
                .resource_mut::<DirtySpecializations>()
                .views
                .clear();
            if view.is_some() {
                app.insert_resource(ShadowMaskBypass { view });
            } else {
                app.world_mut().remove_resource::<ShadowMaskBypass>();
            }
            app.update();
            let dirty = &app.world().resource::<DirtySpecializations>().views;
            assert_eq!(dirty.len(), expected.len());
            assert!(expected.iter().all(|view| dirty.contains(view)));
        }
    }

    #[test]
    fn sparse_csv_separates_unobserved_views_and_physical_mesh_workload() {
        let mut timeline = RenderTimeline::new(Clock::new(), Arc::new(AtomicU64::new(0)));
        let mut data = Vec::new();
        for row in [7, 8, 16] {
            assert!(timeline.extract(row, Snapshot::test(row), 40));
            let mut frame = timeline.frame.take().unwrap();
            if row == 16 {
                let mesh = AssetId::<Mesh>::default();
                let counts = Counts {
                    ready: 2,
                    instances: 9,
                    triangles: 27,
                    source_triangles: 81,
                    replaced: 2,
                    replaced_instances: 9,
                    mask_instances: 7,
                    mask_triangles: 21,
                    unready: 1,
                    unsupported: 3,
                    other: 4,
                    outside_groups: 1,
                    outside_instances: 2,
                    outside_triangles: 6,
                };
                frame.shadows = Some(Box::new(Sample {
                    omitted_views: 0,
                    views: vec![ViewSample {
                        footprint: Some((3, std::time::Duration::from_nanos(150), 1)),
                        role: "main",
                        camera: Some(Entity::PLACEHOLDER),
                        kind: "directional",
                        light: Entity::PLACEHOLDER,
                        subview: 2,
                        shadow: Entity::PLACEHOLDER,
                        mask_bypass: true,
                        texel_size: Some(0.25),
                        far_bound: Some(64.),
                        direct: true,
                        occlusion: false,
                        phase_present: true,
                        pending: Some(5),
                        batchable_bins: 0,
                        multidraw_sets: 0,
                        nonmesh_bins: 0,
                        totals: counts,
                        meshes: BTreeMap::from([((mesh, Some(mesh)), counts)]),
                        omitted_mesh_bins: 0,
                    }],
                }));
            }
            write(&frame, &mut data).unwrap();
        }
        let csv = String::from_utf8(data).unwrap();
        let rows: Vec<_> = csv
            .lines()
            .map(|line| line.split(',').collect::<Vec<_>>())
            .collect();
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|r| r.len() == HEADER.split(',').count()));
        assert_eq!(&rows[0][..2], ["8", "unobserved"]);
        assert_eq!(&rows[1][..2], ["16", "sample"]);
        assert_eq!(&rows[2][..3], ["16", "view", "main"]);
        assert_eq!(&rows[3][..3], ["16", "mesh", "main"]);
        assert_eq!(&rows[3][8..10], ["0.25", "64"]);
        assert_eq!(rows[3][17], handle_text(AssetId::<Mesh>::default()));
        assert_eq!(&rows[3][18..25], ["10", "2", "9", "27", "1", "3", "4"]);
        assert_eq!(&rows[2][18..25], &rows[3][18..25]);
        assert_eq!(
            &rows[3][28..],
            ["81", "2", "9", "7", "21", "true", "1", "2", "6", "", "", ""]
        );
        assert_eq!(&rows[2][37..], ["3", "150", "1"]);
        assert!(rows[2][27].is_empty());
        assert_eq!(rows[3][27], handle_text(AssetId::<Mesh>::default()));
    }
}
