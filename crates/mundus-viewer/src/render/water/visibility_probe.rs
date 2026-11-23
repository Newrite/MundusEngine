//! One diagnostic sample of the authored water draw against the primary opaque depth.
mod taps;

use super::{MainEye, WaterBounds};
use crate::{geometry::MeshStream, terrain::TerrainStream, texture::TextureStream};
use bevy::{
    camera::{MainPassResolutionOverride, Viewport, visibility::RenderLayers},
    core_pipeline::{
        Core3d, Core3dSystems,
        core_3d::{Transparent3d, main_transparent_pass_3d},
        oit::OrderIndependentTransparencySettings,
    },
    diagnostic::FrameCount,
    pbr::{
        DrawMaterial, MaterialFragmentShader, MaterialVertexShader, PlanarBinding,
        PlanarWaterCapture, PlanarWaterLink, PlanarWaterReceiver, RenderMaterialInstances,
        RenderMeshInstances, SnapshotTexture, Transmissive3d, main_transmissive_pass_3d,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp,
        camera::{ExtractedCamera, TemporalJitter},
        render_phase::{
            DrawFunctions, DrawOutcome, PhaseItem, PhaseItemExtraIndex, ViewSortedRenderPhases,
        },
        render_resource::{
            BufferDescriptor, BufferUsages, CompareFunction, Extent3d, LoadOp, Operations,
            PipelineCache, RenderPassColorAttachment, RenderPassDepthStencilAttachment,
            RenderPassDescriptor, StoreOp, TextureDescriptor, TextureDimension, TextureFormat,
            TextureUsages,
        },
        renderer::{RenderContext, ViewQuery},
        sync_world::MainEntity,
        view::{ExtractedView, RenderVisibleEntities, ViewDepthStencilTexture, ViewTarget},
    },
};
use bevy_water::water::material::StandardWaterMaterial;
use std::path::PathBuf;

#[derive(Resource)]
struct Probe {
    min_frame: u32,
    frame: u32,
    link: Option<PlanarWaterLink>,
    surfaces: Vec<Surface>,
    tap_path: Option<PathBuf>,
    tap_roi: Option<[u32; 4]>,
}

struct Surface {
    entity: MainEntity,
    mesh: AssetId<Mesh>,
    material: AssetId<StandardWaterMaterial>,
    authored: bool,
}

pub(super) fn install(app: &mut App) {
    let Some(min_frame) = std::env::var("MUNDUS_PLANAR_WATER_VISIBILITY")
        .ok()
        .and_then(|frame| frame.parse().ok())
    else {
        return;
    };
    let tap_path = std::env::var_os("MUNDUS_PLANAR_WATER_TAPS").map(PathBuf::from);
    let mut tap_roi = None;
    if tap_path.is_some()
        && let Ok(value) = std::env::var("MUNDUS_PLANAR_WATER_TAPS_ROI")
    {
        let values: Result<Vec<u32>, _> = value.split(',').map(str::parse).collect();
        tap_roi = values
            .ok()
            .and_then(|values| <[u32; 4]>::try_from(values).ok());
        if !tap_roi.is_some_and(|[_, _, w, h]| {
            w != 0 && h != 0 && u64::from(w) * u64::from(h) <= taps::MAX_RECORDS
        }) {
            warn!("planar water tap ROI must be x,y,w,h with nonzero bounded area");
            return;
        }
    }
    app.sub_app_mut(RenderApp)
        .insert_resource(Probe {
            min_frame,
            frame: 0,
            link: None,
            surfaces: Vec::new(),
            tap_path,
            tap_roi,
        })
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Core3d,
            record
                .after(main_transmissive_pass_3d)
                .before(main_transparent_pass_3d)
                .in_set(Core3dSystems::MainPass),
        );
}

fn extract(
    mut probe: ResMut<Probe>,
    frame: Extract<Res<FrameCount>>,
    eye: Extract<Query<(&PlanarWaterReceiver, Option<&RenderLayers>), With<MainEye>>>,
    waters: Extract<
        Query<(
            Entity,
            &Mesh3d,
            &MeshMaterial3d<StandardWaterMaterial>,
            Option<&WaterBounds>,
            Option<&RenderLayers>,
        )>,
    >,
    materials: Extract<Res<Assets<StandardWaterMaterial>>>,
    meshes: Extract<Res<MeshStream>>,
    terrain: Extract<Res<TerrainStream>>,
    textures: Extract<Res<TextureStream>>,
) {
    probe.link = None;
    probe.surfaces.clear();
    probe.frame = frame.0;
    if frame.0 < probe.min_frame || !meshes.settled() || !terrain.settled() || !textures.settled() {
        return;
    }
    let Ok((receiver, eye_layers)) = eye.single() else {
        return;
    };
    let default_layers = RenderLayers::default();
    let eye_layers = eye_layers.unwrap_or(&default_layers);
    probe.link = Some(receiver.0);
    probe.surfaces.extend(
        waters
            .iter()
            .filter_map(|(id, mesh, material, bounds, layers)| {
                if !eye_layers.intersects(layers.unwrap_or(&default_layers)) {
                    return None;
                }
                let authored = bounds.and_then(|bounds| bounds.horizontal_height)
                    == Some(receiver.0.plane_height)
                    && materials.get(&material.0).is_some_and(|m| {
                        m.extension.flow.is_some()
                            && m.extension.planar_reflections
                            && matches!(m.base.alpha_mode, AlphaMode::Blend)
                    });
                Some(Surface {
                    entity: id.into(),
                    mesh: mesh.id(),
                    material: material.id(),
                    authored,
                })
            }),
    );
}

fn water_draws<'a>(
    world: &'a World,
    view: &ExtractedView,
    visible: &RenderVisibleEntities,
    surfaces: &[Surface],
    format: TextureFormat,
) -> Result<Vec<&'a Transparent3d>, &'static str> {
    let phase = world.resource::<ViewSortedRenderPhases<Transparent3d>>();
    let phase = phase
        .get(&view.retained_view_entity)
        .ok_or("transparent phase pending")?;
    let meshes = world.resource::<RenderMeshInstances>();
    let materials = world.resource::<RenderMaterialInstances>();
    let prepared = world.resource::<bevy::render::erased_render_asset::ErasedRenderAssets<bevy::pbr::PreparedMaterial>>();
    let cache = world.resource::<PipelineCache>();
    let stock = world
        .resource::<DrawFunctions<Transparent3d>>()
        .read()
        .id::<DrawMaterial>();
    let visible = visible.get::<Mesh3d>().ok_or("mesh visibility pending")?;
    let mut roster = Vec::new();
    let mut slot = 0;
    while let Some((_, item)) = phase.items.get_index(slot) {
        let members = item.batch_range().len().max(1);
        let listed = (slot..slot + members)
            .filter_map(|i| phase.items.get_index(i))
            .filter_map(|(_, entry)| {
                surfaces
                    .iter()
                    .find(|surface| surface.entity == entry.main_entity())
            })
            .collect::<Vec<_>>();
        slot += members;
        let Some(surface) = listed.first() else {
            continue;
        };
        if !surface.authored || item.main_entity() != surface.entity || listed.len() != 1 {
            return Err("unsupported displaced or mixed water batch");
        }
        let material = materials
            .instances
            .get(&surface.entity)
            .map(|instance| instance.asset_id)
            .ok_or("water material pending")?;
        if item.batch_range().len() != 1
            || item.draw_function() != stock
            || !item.indexed
            || matches!(
                item.extra_index(),
                PhaseItemExtraIndex::IndirectParametersIndex { .. }
            )
            || material != surface.material.untyped()
            || meshes.mesh_asset_id(surface.entity) != Some(surface.mesh)
        {
            return Err("water draw does not match the extracted authored source");
        }
        let material = prepared
            .get(material)
            .ok_or("prepared water material pending")?;
        cache
            .get_render_pipeline(item.pipeline)
            .ok_or("water pipeline pending")?;
        let pipeline = cache.get_render_pipeline_descriptor(item.pipeline);
        let fragment = pipeline
            .fragment
            .as_ref()
            .ok_or("water pipeline has no fragment shader")?;
        let Some(depth) = pipeline.depth_stencil.as_ref() else {
            return Err("water pipeline has no depth test");
        };
        let authored = "AUTHORED_WATER_SURFACE".into();
        if material
            .properties
            .get_shader(MaterialVertexShader)
            .map(|shader| shader.id())
            != Some(pipeline.vertex.shader.id())
            || material
                .properties
                .get_shader(MaterialFragmentShader)
                .map(|shader| shader.id())
                != Some(fragment.shader.id())
            || !pipeline.vertex.shader_defs.contains(&authored)
            || !fragment.shader_defs.contains(&authored)
            || !fragment
                .shader_defs
                .contains(&"WATER_SCREEN_REFLECTION".into())
            || fragment.shader_defs.iter().any(|def| {
                [
                    "SKIP_WATER_PLANAR",
                    "MATERIAL_OIT_ENABLED",
                    "VISIBILITY_RANGE_DITHER",
                ]
                .iter()
                .any(|name| *def == (*name).into())
            })
            || depth.format != TextureFormat::Depth32Float
            || depth.depth_compare != Some(CompareFunction::GreaterEqual)
            || depth.depth_write_enabled != Some(false)
            || pipeline.multisample.count != 1
            || pipeline
                .fragment
                .as_ref()
                .and_then(|f| f.targets.first())
                .and_then(Option::as_ref)
                .map(|target| target.format)
                != Some(format)
        {
            return Err("water pipeline does not have the supported authored reverse-Z contract");
        }
        roster.push(item);
    }
    if surfaces.iter().any(|surface| {
        visible.entity_pair_is_visible(Entity::PLACEHOLDER, surface.entity)
            && !roster
                .iter()
                .any(|item| item.main_entity() == surface.entity)
    }) {
        return Err("visible water is missing from the prepared draw roster");
    }
    Ok(roster)
}

fn record(
    world: &World,
    eye: ViewQuery<
        (
            &ExtractedView,
            &ExtractedCamera,
            &ViewTarget,
            &ViewDepthStencilTexture,
            &PlanarWaterReceiver,
            Option<&PlanarBinding>,
            &RenderVisibleEntities,
            Option<&MainPassResolutionOverride>,
            Option<&TemporalJitter>,
        ),
        Without<OrderIndependentTransparencySettings>,
    >,
    mirrors: Query<(&PlanarWaterCapture, Option<&SnapshotTexture>)>,
    frame: Res<FrameCount>,
    probe: Res<Probe>,
    mut sampled: Local<bool>,
    mut last_decline: Local<Option<&'static str>>,
    mut tap_pipeline: Local<taps::Pipeline>,
    mut ctx: RenderContext,
) {
    if *sampled {
        return;
    }
    let entity = eye.entity();
    let (view, camera, target, depth, receiver, binding, visible, resolution, jitter) =
        eye.into_inner();
    let link = receiver.0;
    let current_mirror = mirrors.iter().find(|(capture, _)| capture.0 == link);
    if probe.frame != frame.0
        || probe.link != Some(link)
        || view.retained_view_entity.main_entity.id() != link.eye
        || current_mirror.is_none()
    {
        return;
    }
    let current_frame = frame.0;
    let mut decline = |reason| {
        if *last_decline != Some(reason) {
            *last_decline = Some(reason);
            info!(
                app_frame = current_frame,
                eye = link.eye.to_bits(),
                generation = link.revision,
                reason,
                "planar water visibility sample unavailable"
            );
        }
    };
    if probe.surfaces.is_empty() {
        decline("no current water surface on the receiving eye layers");
        return;
    }
    if world
        .resource::<ViewSortedRenderPhases<Transmissive3d>>()
        .get(&view.retained_view_entity)
        .is_some_and(|phase| !phase.items.is_empty())
    {
        decline("transmission may have changed opaque D32");
        return;
    }
    let primary = depth.texture();
    let hdr = target.main_texture();
    let extent = primary.size();
    if primary.format() != TextureFormat::Depth32Float
        || primary.sample_count() != 1
        || hdr.sample_count() != 1
        || extent != hdr.size()
        || camera.physical_target_size != Some(UVec2::new(extent.width, extent.height))
        || view.viewport.xy() != UVec2::ZERO
        || view.viewport.zw() != UVec2::new(extent.width, extent.height)
        || resolution.is_some_and(|r| r.0 != view.viewport.zw())
    {
        decline("the physical view is not full-resolution single-sample D32");
        return;
    }
    let roster = match water_draws(world, view, visible, &probe.surfaces, hdr.format()) {
        Ok(roster) if !roster.is_empty() => roster,
        Ok(_) => {
            decline("closed prepared phase contains no visible water draw");
            return;
        }
        Err(reason) => {
            decline(reason);
            return;
        }
    };
    let Some(depth_view) = depth.attachment.depth_stencil_views().depth_only_view() else {
        decline("primary D32 view missing");
        return;
    };
    let roi = probe.tap_roi;
    if let Some(path) = &probe.tap_path {
        if roi.is_some_and(|[x, y, w, h]| {
            x.checked_add(w).is_none_or(|right| right > extent.width)
                || y.checked_add(h).is_none_or(|bottom| bottom > extent.height)
        }) {
            decline("tap ROI lies outside the physical receiving viewport");
            return;
        }
        let Some(snapshot) = current_mirror.and_then(|(_, snapshot)| snapshot) else {
            decline("current planar tap export missing");
            return;
        };
        let export = snapshot.texture();
        if !binding.is_some_and(|binding| binding.references_snapshot(snapshot))
            || export.format() != TextureFormat::Rgba16Float
            || roster.len() != 1
        {
            decline("tap receipt requires the current HDR export and one stock water draw");
            return;
        }
        let source = taps::Source {
            frame: current_frame,
            eye: link.eye.to_bits(),
            mirror: link.mirror.to_bits(),
            generation: link.revision,
            screen: [extent.width, extent.height],
            roi,
            export: [export.width(), export.height()],
            depth_texture: format!("{:?}", primary.id()),
            export_texture: format!("{:?}", export.id()),
            order: 0,
            world_from_view: view.world_from_view.to_matrix().to_cols_array(),
            clip_from_view: view.clip_from_view.to_cols_array(),
            jitter: jitter.map(|jitter| jitter.offset.to_array()),
        };
        let viewport = Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution);
        match taps::record(
            world,
            entity,
            roster[0],
            depth_view,
            viewport.as_ref(),
            source,
            path,
            &mut tap_pipeline,
            &mut ctx,
        ) {
            Ok(()) => *sampled = true,
            Err(reason) => {
                decline(reason);
                return;
            }
        }
    }
    let device = ctx.render_device();
    let make_target = |format, label| {
        device.create_texture(&TextureDescriptor {
            label: Some(label),
            size: Extent3d {
                depth_or_array_layers: 1,
                ..extent
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
    };
    let color_capture = make_target(hdr.format(), "planar water query private HDR");
    let clear_depth = make_target(primary.format(), "planar water query clear D32");
    let color_view = color_capture.create_view(&default());
    let clear_view = clear_depth.create_view(&default());
    let query_count = if roi.is_some() { 4 } else { 2 };
    let result_bytes = u64::from(query_count) * 8;
    let queries = device
        .wgpu_device()
        .create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("planar water opaque-depth and clear-depth queries"),
            ty: wgpu::QueryType::Occlusion,
            count: query_count,
        });
    let small = |usage| {
        device.create_buffer(&BufferDescriptor {
            label: Some("planar water query readback"),
            size: result_bytes,
            usage,
            mapped_at_creation: false,
        })
    };
    let resolve = small(BufferUsages::QUERY_RESOLVE | BufferUsages::COPY_SRC);
    let readback = small(BufferUsages::MAP_READ | BufferUsages::COPY_DST);
    let viewport = Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution);
    let mut draw_functions = world.resource::<DrawFunctions<Transparent3d>>().write();
    draw_functions.prepare(world);
    let mut orders = [0; 4];
    for (index, (attachment, load)) in [
        (depth_view, LoadOp::Load),
        (&clear_view, LoadOp::Clear(0.0)),
        (depth_view, LoadOp::Load),
        (&clear_view, LoadOp::Clear(0.0)),
    ]
    .into_iter()
    .take(query_count as usize)
    .enumerate()
    {
        let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("planar water visibility query"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &color_view,
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(default()),
                    store: StoreOp::Discard,
                },
            })],
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: attachment,
                stencil_ops: None,
                depth_ops: Some(Operations {
                    load,
                    store: StoreOp::Store,
                }),
            }),
            occlusion_query_set: Some(&queries),
            ..default()
        });
        if let Some(viewport) = &viewport {
            pass.set_camera_viewport(viewport);
        }
        if index >= 2
            && let Some([x, y, w, h]) = roi
        {
            pass.set_scissor_rect(x, y, w, h);
        }
        pass.start_draw_census();
        pass.begin_occlusion_query(index as u32);
        let drawn = roster.iter().all(|item| {
            draw_functions
                .get_mut(item.draw_function())
                .is_some_and(|draw| {
                    matches!(
                        draw.draw_observed(world, &mut pass, entity, item),
                        Ok(DrawOutcome::Success)
                    )
                })
        });
        pass.end_occlusion_query();
        let census = pass.end_draw_census().expect("active draw census");
        if !drawn
            || census.draws != roster.len() as u64
            || census.direct_draws != census.draws
            || census.raw_accesses != 0
        {
            decline("prepared water did not issue its exact direct commands");
            return;
        }
        orders[index] = census.direct_order;
    }
    if orders[..query_count as usize]
        .iter()
        .any(|&order| order != orders[0])
    {
        decline("real and clear-depth draws differ");
        return;
    }
    let encoder = ctx.command_encoder();
    encoder.resolve_query_set(&queries, 0..query_count, &resolve, 0);
    encoder.copy_buffer_to_buffer(&resolve, 0, &readback, 0, result_bytes);
    let mapped = readback.clone();
    let depth_id = primary.id();
    let view_matrix = view.world_from_view.to_matrix().to_cols_array();
    let projection = view.clip_from_view.to_cols_array();
    let clip_override = view.clip_from_world.map(|matrix| matrix.to_cols_array());
    let jitter = jitter.map(|jitter| jitter.offset);
    let sources = roster
        .iter()
        .map(|item| {
            let source = probe
                .surfaces
                .iter()
                .find(|s| s.entity == item.main_entity())
                .expect("verified stock water source");
            (
                source.entity.id().to_bits(),
                source.mesh,
                source.material,
                item.pipeline.id(),
            )
        })
        .collect::<Vec<_>>();
    let order = orders[0];
    encoder.map_buffer_on_submit(&readback, wgpu::MapMode::Read, .., move |result| {
        if let Err(error) = result {
            warn!(app_frame = current_frame, %error, "planar water visibility map failed");
            return;
        }
        let Ok(bytes) = mapped.slice(..).get_mapped_range() else {
            warn!(
                app_frame = current_frame,
                "planar water visibility map missing range"
            );
            return;
        };
        let raw_depth_test = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let raw_clear_depth = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let raw_roi_depth_test = roi.map(|_| u64::from_le_bytes(bytes[16..24].try_into().unwrap()));
        let raw_roi_clear_depth =
            roi.map(|_| u64::from_le_bytes(bytes[24..32].try_into().unwrap()));
        drop(bytes);
        mapped.unmap();
        let status = if raw_clear_depth == 0 || raw_depth_test > raw_clear_depth {
            "clear-depth control unqualified"
        } else if raw_depth_test == 0 {
            "no water samples pass primary D32"
        } else {
            "water samples pass primary D32"
        };
        info!(
            app_frame = current_frame,
            eye = link.eye.to_bits(),
            mirror = link.mirror.to_bits(),
            generation = link.revision,
            width = extent.width,
            height = extent.height,
            ?depth_id,
            ?view_matrix,
            ?projection,
            ?clip_override,
            ?jitter,
            ?sources,
            order,
            raw_depth_test,
            raw_clear_depth,
            ?raw_roi_depth_test,
            ?raw_roi_clear_depth,
            status,
            "planar water visibility submitted"
        );
    });
    *sampled = true;
}
