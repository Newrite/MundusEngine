//! A current-view opaque color/depth input for forward transparent materials.
pub(crate) mod planar_shadow_bounds;
pub(crate) mod forward_capture;
pub use forward_capture::{ForwardCaptures, RequestPlanarForwardCapture, install_planar_forward_capture};
pub(crate) mod planar_donors;
pub use planar_donors::PlanarDonorBudget;
pub(crate) mod planar_shadows;
pub(crate) mod planar_surface;
pub use planar_shadows::{PlanarDonorReport, PlanarShadowFootprints, PlanarSurfaceShadows};
pub use planar_surface::PlanarSurfaceSource;
use bevy_app::{App, Plugin};
use bevy_asset::{AssetId, AssetServer, embedded_asset};
use bevy_camera::{Camera3d, Camera3dDepthLoadOp, NormalizedRenderTarget};
use bevy_core_pipeline::{
    FullscreenShader,
    core_3d::{
        AlphaMask3d, Opaque3d, main_opaque_pass_3d, main_transparent_pass_3d,
        prepare_core_3d_depth_textures,
    },
    prepass::ViewPrepassTextures,
    schedule::{Core3d, Core3dSystems},
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::{entity::ContainsEntity, prelude::*};
use bevy_image::Image;
use bevy_math::{UVec2, Vec3, Vec4Swizzles};
use bevy_render::{
    Render, RenderApp, RenderStartup, RenderSystems,
    camera::ExtractedCamera,
    diagnostic::RecordDiagnostics,
    extract_component::{ExtractComponent, ExtractComponentPlugin},
    render_phase::ViewBinnedRenderPhases,
    render_resource::{binding_types::*, *},
    renderer::{RenderContext, RenderDevice, RenderGraph, RenderGraphSystems, ViewQuery},
    view::{
        ExtractedView, Msaa, ViewDepthStencilTexture, ViewTarget, ViewUniform, ViewUniformOffset,
        ViewUniforms, prepare_view_uniforms,
    },
};

/// Attach to an HDR camera with sampleable single-sample depth. A space revision
/// change releases its old snapshot. The pass overwrites every texel every frame.
#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct OpaqueSnapshot {
    pub space_revision: u64,
}

mod history;
pub use history::{SsrHistoryBudget, SsrHistoryPass};

/// Normalized identity of the receiving target. Texture views and external targets
/// have no owner contract here and cannot consume the planar image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaterEyeTarget {
    Image(AssetId<Image>),
    Window(Entity),
}

/// A reciprocal contract for the single mirror and the eye allowed to sample it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlanarWaterLink {
    pub eye: Entity,
    pub mirror: Entity,
    pub eye_target: WaterEyeTarget,
    pub mirror_target: AssetId<Image>,
    pub plane_height: f32,
    pub revision: u64,
}

#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct PlanarWaterReceiver(pub PlanarWaterLink);

#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct PlanarWaterCapture(pub PlanarWaterLink);

impl PlanarWaterCapture {
    /// Report the camera that actually produced this job, including a mismatched
    /// link. A link is independently verified before a receiver may sample it.
    pub fn diagnostic_view(&self, camera: Entity) -> bevy_render::diagnostic::RawGpuView {
        bevy_render::diagnostic::RawGpuView {
            role: "planar_mirror", camera: camera.to_bits(), eye: Some(self.0.eye.to_bits()),
            generation: Some(self.0.revision),
        }
    }
}

#[derive(Component)]
pub struct PlanarBinding {
    pub(crate) view: TextureView,
    pub(crate) offset: u32,
}

/// Installs the opt-in half-resolution opaque color/depth pass.
pub struct OpaqueSnapshotPlugin;

impl Plugin for OpaqueSnapshotPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "opaque_snapshot.wesl");
        app.add_plugins(ExtractComponentPlugin::<OpaqueSnapshot>::default());
        app.add_plugins(ExtractComponentPlugin::<SsrHistoryBudget>::default());
        app.add_plugins((
            ExtractComponentPlugin::<PlanarWaterReceiver>::default(),
            ExtractComponentPlugin::<PlanarWaterCapture>::default(),
            ExtractComponentPlugin::<PlanarSurfaceShadows>::default(),
            ExtractComponentPlugin::<PlanarDonorBudget>::default(),
            ExtractComponentPlugin::<crate::PlanarDepthRetention>::default(),
        ));
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render
                .init_resource::<planar_shadows::TransmittedReaders>()
                .init_resource::<PlanarShadowFootprints>()
                .init_resource::<planar_donors::Donors>()
                .init_resource::<planar_donors::DonorRequests>()
                .add_systems(bevy_render::ExtractSchedule, planar_donors::extract)
                .add_systems(bevy_render::ExtractSchedule, planar_shadows::extract_transmission)
                .add_systems(Render, planar_shadows::prepare
                    .after(bevy_render::material_bind_groups::prepare_material_bind_groups)
                    .in_set(RenderSystems::PrepareBindGroups))
                .add_systems(RenderStartup, init)
                .add_systems(
                    Render,
                    prepare
                        .after(prepare_core_3d_depth_textures)
                        .in_set(RenderSystems::PrepareResources),
                )
                .add_systems(
                    Render,
                    history::prepare
                        .after(prepare)
                        .in_set(RenderSystems::PrepareResources),
                )
                .add_systems(
                    Render,
                    prepare_planar
                        .after(prepare)
                        .after(prepare_view_uniforms)
                        .in_set(RenderSystems::PrepareResources),
                )
                .add_systems(RenderGraph, clear_planar.in_set(RenderGraphSystems::Begin))
                .add_systems(
                    Core3d,
                    capture
                        .in_set(OpaqueSnapshotPass)
                        .after(main_opaque_pass_3d)
                        .before(crate::main_transmissive_pass_3d)
                        .before(main_transparent_pass_3d)
                        .in_set(Core3dSystems::MainPass),
                );
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, SystemSet)]
pub(crate) struct OpaqueSnapshotPass;

/// Opaque color/depth storage owned by one extracted camera entity.
#[derive(Component)]
pub struct SnapshotTexture {
    texture: Texture,
    pub(crate) view: TextureView,
    revision: u64,
    divisor: u32,
    history: Option<history::History>,
}

impl SnapshotTexture {
    /// Actual HDR export used by this eye's receivers (RGB and linear view depth).
    pub fn texture(&self) -> &Texture {
        &self.texture
    }

    /// Read after the opaque export in the same view's schedule.
    pub fn history_pass(&self) -> SsrHistoryPass {
        self.history.as_ref().map_or(SsrHistoryPass::Unallocated, history::History::pass)
    }
}

#[derive(Resource)]
struct SnapshotPipeline {
    layout: BindGroupLayoutDescriptor,
    temporal_layout: BindGroupLayoutDescriptor,
    temporal: std::sync::OnceLock<CachedRenderPipelineId>,
    temporal_descriptor: RenderPipelineDescriptor,
    id: CachedRenderPipelineId,
    full: CachedRenderPipelineId,
}

fn init(
    mut commands: Commands,
    cache: Res<PipelineCache>,
    assets: Res<AssetServer>,
    fullscreen: Res<FullscreenShader>,
) {
    let layout = BindGroupLayoutDescriptor::new(
        "opaque snapshot input",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::FRAGMENT,
            (
                texture_2d(TextureSampleType::Float { filterable: false }),
                texture_depth_2d(),
                uniform_buffer::<ViewUniform>(true),
            ),
        ),
    );
    let mut descriptor = RenderPipelineDescriptor {
        label: Some("opaque snapshot".into()),
        layout: vec![layout.clone()],
        vertex: fullscreen.to_vertex_state(),
        fragment: Some(FragmentState {
            shader: assets.load("embedded://bevy_pbr/opaque_snapshot.wesl"),
            targets: vec![Some(ColorTargetState {
                format: TextureFormat::Rgba16Float,
                blend: None,
                write_mask: ColorWrites::ALL,
            })],
            ..Default::default()
        }),
        ..Default::default()
    };
    let id = cache.queue_render_pipeline(descriptor.clone());
    let temporal_layout = BindGroupLayoutDescriptor::new(
        "SSR radiance history",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::FRAGMENT,
            (
                texture_2d(TextureSampleType::Float { filterable: false }),
                texture_depth_2d(),
                uniform_buffer::<ViewUniform>(true),
                texture_2d(TextureSampleType::Float { filterable: false }),
                uniform_buffer::<ViewUniform>(false),
            ),
        ),
    );
    let mut temporal = descriptor.clone();
    temporal.layout = vec![temporal_layout.clone()];
    temporal
        .fragment
        .as_mut()
        .unwrap()
        .shader_defs
        .push("SSR_HISTORY".into());
    descriptor
        .fragment
        .as_mut()
        .unwrap()
        .shader_defs
        .push("PLANAR_EXPORT".into());
    let full = cache.queue_render_pipeline(descriptor);
    commands.insert_resource(SnapshotPipeline {
        layout,
        id,
        full,
        temporal_layout,
        temporal: Default::default(),
        temporal_descriptor: temporal,
    });
}

fn prepare(
    mut commands: Commands,
    device: Res<RenderDevice>,
    views: Query<(
        Entity,
        Option<&OpaqueSnapshot>,
        Option<&PlanarWaterCapture>,
        &ViewTarget,
        &ViewDepthStencilTexture,
        &Msaa,
        Option<&SnapshotTexture>,
    )>,
    removed: Query<
        Entity,
        (
            With<SnapshotTexture>,
            Without<OpaqueSnapshot>,
            Without<PlanarWaterCapture>,
        ),
    >,
) {
    for entity in &removed {
        commands.entity(entity).remove::<SnapshotTexture>();
    }
    for (entity, settings, mirror, target, depth, msaa, previous) in &views {
        let (revision, divisor) = match (settings, mirror) {
            (Some(s), None) => (s.space_revision, 2),
            (None, Some(m)) => (m.0.revision, 1),
            _ => {
                if previous.is_some() {
                    commands.entity(entity).remove::<SnapshotTexture>();
                }
                continue;
            }
        };
        let color = target.main_texture();
        let depth = depth.texture();
        if target.main_texture_format() != TextureFormat::Rgba16Float
            || msaa.samples() != 1
            || !color.usage().contains(TextureUsages::TEXTURE_BINDING)
            || !depth.usage().contains(TextureUsages::TEXTURE_BINDING)
            || depth.size() != color.size()
            || depth.sample_count() != 1
        {
            if previous.is_some() {
                commands.entity(entity).remove::<SnapshotTexture>();
            }
            continue;
        }
        let size = Extent3d {
            width: color.width().div_ceil(divisor),
            height: color.height().div_ceil(divisor),
            depth_or_array_layers: 1,
        };
        if previous.is_some_and(|old| {
            old.texture.size() == size && old.revision == revision && old.divisor == divisor
        }) {
            continue;
        }
        let label = if mirror.is_some() {
            "mundus.lighting/reflection/planar_export"
        } else {
            "mundus.lighting/reflection/ssr_radiance"
        };
        let texture = snapshot_texture(&device, size, label);
        let view = texture.create_view(&TextureViewDescriptor::default());
        commands.entity(entity).insert(SnapshotTexture {
            texture,
            view,
            revision,
            divisor,
            history: None,
        });
    }
}

fn snapshot_texture(device: &RenderDevice, size: Extent3d, label: &'static str) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: TextureFormat::Rgba16Float,
        usage: TextureUsages::RENDER_ATTACHMENT
            | TextureUsages::TEXTURE_BINDING
            | TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

pub(crate) fn eye_target(camera: &ExtractedCamera) -> Option<WaterEyeTarget> {
    match &camera.target {
        Some(NormalizedRenderTarget::Image(image)) => {
            Some(WaterEyeTarget::Image(image.handle.id()))
        }
        Some(NormalizedRenderTarget::Window(window)) => {
            Some(WaterEyeTarget::Window(window.entity()))
        }
        _ => None,
    }
}

/// A matching target is insufficient if the auxiliary camera was parked while
/// the observer moved. Check the extracted transforms and actual GPU clip plane.
fn matches_mirror(eye: &ExtractedView, mirror: &ExtractedView, plane_height: f32) -> bool {
    let a = eye.world_from_view.compute_transform();
    let b = mirror.world_from_view.compute_transform();
    let reflect = |v: Vec3| Vec3::new(v.x, -v.y, v.z);
    let distance = a.translation.y - plane_height;
    let position = Vec3::new(a.translation.x, plane_height - distance, a.translation.z);
    let near = mirror.clip_from_view.row(3) - mirror.clip_from_view.row(2);
    let near = near / near.truncate().length();
    let up = b.rotation.inverse() * Vec3::Y;
    distance > 0.0
        && !mirror.invert_culling
        && !eye.invert_culling
        && b.translation.abs_diff_eq(position, 0.001)
        && (*b.forward()).abs_diff_eq(reflect(*a.forward()), 1e-4)
        && (*b.up()).abs_diff_eq(reflect(*a.up()), 1e-4)
        && near.truncate().abs_diff_eq(up, 1e-4)
        && (near.w + distance).abs() <= distance * 1e-4 + 0.0001
        && (eye.clip_from_view.y_axis.y - mirror.clip_from_view.y_axis.y).abs() < 1e-4
}

fn prepare_planar(
    mut commands: Commands,
    opaque: Res<ViewBinnedRenderPhases<Opaque3d>>,
    mask: Res<ViewBinnedRenderPhases<AlphaMask3d>>,
    receivers: Query<(
        Entity,
        &PlanarWaterReceiver,
        &ExtractedCamera,
        &ExtractedView,
    )>,
    mirrors: Query<
        (
            &PlanarWaterCapture,
            &Camera3d,
            &ExtractedCamera,
            &ExtractedView,
            &ViewUniformOffset,
            &SnapshotTexture,
        ),
        Without<OpaqueSnapshot>,
    >,
    previous: Query<Entity, With<PlanarBinding>>,
) {
    let mut valid = None;
    if let Ok((entity, receiver, eye, view)) = receivers.single()
        && let Ok((capture, camera_3d, mirror, mirror_view, offset, snapshot)) = mirrors.single()
    {
        let link = receiver.0;
        let size = UVec2::new(view.viewport.z.div_ceil(2), view.viewport.w.div_ceil(2));
        if link == capture.0
            && link.eye != link.mirror
            && link.eye_target != WaterEyeTarget::Image(link.mirror_target)
            && view.retained_view_entity.main_entity.id() == link.eye
            && mirror_view.retained_view_entity.main_entity.id() == link.mirror
            && eye_target(eye) == Some(link.eye_target)
            && eye_target(mirror) == Some(WaterEyeTarget::Image(link.mirror_target))
            && matches_mirror(view, mirror_view, link.plane_height)
            && eye.hdr && mirror.hdr && mirror.sorted_camera_index_for_target == 0
            && matches!(camera_3d.depth_load_op, Camera3dDepthLoadOp::Clear(0.0))
            && mirror.order < eye.order
            // MainOpaquePass skips the whole depth/color pass if either phase is missing.
            && opaque.contains_key(&mirror_view.retained_view_entity)
            && mask.contains_key(&mirror_view.retained_view_entity)
            && snapshot.revision == link.revision
            && mirror_view.viewport.xy() == UVec2::ZERO
            && mirror_view.viewport.zw() == size
            && size == UVec2::new(snapshot.texture.width(), snapshot.texture.height())
        {
            commands.entity(entity).insert(PlanarBinding {
                view: snapshot.view.clone(),
                offset: offset.offset,
            });
            valid = Some(entity);
        }
    }
    for entity in &previous {
        if Some(entity) != valid {
            commands.entity(entity).remove::<PlanarBinding>();
        }
    }
}

// Clear before the camera driver, including when a prepared mirror skips Core3d.
// Only this frame's successful opaque export can write positive depth afterwards.
fn clear_planar(views: Query<(&SnapshotTexture, &PlanarWaterCapture, Option<&ExtractedView>)>, mut ctx: RenderContext) {
    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    for (snapshot, mirror, view) in &views {
        let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("invalidate planar water capture"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &snapshot.view,
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(Default::default()),
                    store: StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        if let Some(recorder) = diagnostics {
            if let Some(view) = view {
                let owner = mirror.diagnostic_view(view.retained_view_entity.main_entity.id());
                recorder.camera_job(&mut pass, "planar_water_invalidate", owner).end(&mut pass);
            } else {
                recorder.pass_span(&mut pass, "planar_water_invalidate").end(&mut pass);
            }
        }
    }
}

fn capture(
    view: ViewQuery<(
        &ViewTarget,
        &ViewDepthStencilTexture,
        &SnapshotTexture,
        &ViewUniformOffset,
        Option<&OpaqueSnapshot>,
        Option<&PlanarWaterCapture>,
        &ExtractedView,
        &Camera3d,
        Option<&ViewPrepassTextures>,
    )>,
    cache: Res<PipelineCache>,
    pipeline: Res<SnapshotPipeline>,
    uniforms: Res<ViewUniforms>,
    opaque: Res<ViewBinnedRenderPhases<Opaque3d>>,
    mask: Res<ViewBinnedRenderPhases<AlphaMask3d>>,
    forward: Option<Res<ForwardCaptures>>,
    frame: Res<FrameCount>,
    mut ctx: RenderContext,
) {
    let (target, depth, snapshot, offset, settings, mirror, view, camera, prepass) = view.into_inner();
    let temporal = snapshot
        .history
        .as_ref()
        .zip(pipeline.temporal.get().copied())
        .filter(|(h, id)| {
            settings.is_some()
                && h.usable
                && matches!(camera.depth_load_op, Camera3dDepthLoadOp::Clear(0.0))
                && cache.get_render_pipeline(*id).is_some()
        });
    let (revision, id, label) = match (settings, mirror, temporal) {
        (Some(s), None, Some((_, id))) => (s.space_revision, id, "ssr_history_reproject"),
        (Some(s), None, None) => (s.space_revision, pipeline.id, "opaque_snapshot"),
        (None, Some(m), None) => (m.0.revision, pipeline.full, "planar_water_export"),
        _ => return,
    };
    let bindings = depth
        .attachment
        .depth_stencil_views()
        .depth_only_view()
        .zip(uniforms.uniforms.binding())
        .filter(|_| {
            revision == snapshot.revision
                && opaque.contains_key(&view.retained_view_entity)
                && mask.contains_key(&view.retained_view_entity)
        })
        .map(|(depth, uniform)| {
            if let Some((old, _)) = temporal {
                return ctx.render_device().create_bind_group(
                    "SSR reprojected donor",
                    &cache.get_bind_group_layout(&pipeline.temporal_layout),
                    &BindGroupEntries::sequential((
                        target.main_texture_view(),
                        depth,
                        uniform,
                        &old.view,
                        old.uniform.as_entire_binding(),
                    )),
                );
            }
            ctx.render_device().create_bind_group(
                "opaque snapshot source",
                &cache.get_bind_group_layout(&pipeline.layout),
                &BindGroupEntries::sequential((target.main_texture_view(), depth, uniform)),
            )
        });
    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
        label: Some("opaque snapshot"),
        color_attachments: &[Some(RenderPassColorAttachment {
            view: &snapshot.view,
            depth_slice: None,
            resolve_target: None,
            // Clear invalidates prior-frame color even while the writer pipeline compiles.
            ops: Operations {
                load: LoadOp::Clear(Default::default()),
                store: StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    let ready = cache.get_render_pipeline(id).zip(bindings.as_ref());
    let span = diagnostics.pass_span(
        &mut pass,
        if mirror.is_some() && ready.is_none() {
            "planar_water_export_clear_only"
        } else {
            label
        },
    );
    if let Some((gpu, bindings)) = ready {
        pass.set_render_pipeline(gpu);
        pass.set_bind_group(0, bindings, &[offset.offset]);
        pass.draw(0..3, 0..1);
    }
    span.end(&mut pass);
    drop(pass);
    if ready.is_some() && prepass.is_none()
        && let Some(report) = mirror.and_then(|mirror| forward.as_ref()?.exported(
            view.retained_view_entity, mirror.0, frame.0,
            [target.main_texture().id(), depth.texture().id(), snapshot.texture.id()],
        ))
    {
        ctx.command_encoder().on_submitted_work_done(report);
    }
    // Both draw and uniform copy stay on the graphics queue. The next draw
    // sees the exact viewport, jitter and exposure which produced its texture.
    if settings.is_some()
        && ready.is_some()
        && matches!(camera.depth_load_op, Camera3dDepthLoadOp::Clear(0.0))
        && let Some(old) = &snapshot.history
        && let Some(buffer) = uniforms.uniforms.buffer()
    {
        let encoder = ctx.command_encoder();
        let span = diagnostics.time_span(encoder, "ssr_history_view_copy");
        encoder.copy_buffer_to_buffer(
            buffer,
            u64::from(offset.offset),
            &old.uniform,
            0,
            ViewUniform::min_size().get(),
        );
        span.end(encoder);
        old.record_draw(temporal.is_some());
    }
}
