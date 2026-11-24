//! An eye-owned planar donor recorded without a secondary camera or view phases.

use super::{
    OpaqueSnapshot, OpaqueSnapshotPass, ReflectionMemory, SnapshotTexture, WaterEyeTarget,
    eye_target, snapshot_texture,
};
use bevy_app::App;
use bevy_asset::{AssetServer, embedded_asset};
use bevy_camera::{CameraProjection, Projection};
use bevy_core_pipeline::{
    core_3d::main_transparent_pass_3d,
    schedule::{Core3d, Core3dSystems},
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::prelude::*;
use bevy_log::trace;
use bevy_math::{Mat4, UVec2, Vec3, Vec4, Vec4Swizzles};
use bevy_mesh::VertexBufferLayout;
use bevy_render::{
    Render, RenderApp, RenderStartup, RenderSystems,
    camera::ExtractedCamera,
    dedicated_memory::DedicatedGpuReservation,
    diagnostic::{RawGpuView, RecordDiagnostics},
    extract_component::{ExtractComponent, ExtractComponentPlugin},
    render_resource::{binding_types::*, *},
    renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery},
    texture::{FallbackImage, GpuImage},
    view::{ExtractedView, Msaa, ViewUniform},
};
use bevy_transform::components::Transform;
use core::{num::NonZeroU64, ops::Range};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

/// Requests one compact planar donor for this main eye; a failed preparation
/// leaves the eye with no planar depth. Revisions identify the current authored
/// room, geometry/material inputs, and lighting used by the donor producer.
#[derive(Component, ExtractComponent, Clone, Copy, Debug, PartialEq)]
#[extract_app(RenderApp)]
pub struct CompactPlanarReceiver {
    pub eye: Entity,
    pub eye_target: WaterEyeTarget,
    pub room: Entity,
    pub space_revision: u64,
    pub source_generation: NonZeroU64,
    pub shade_generation: NonZeroU64,
    pub plane_height: f32,
    pub size: UVec2,
    /// Color and depth attachment bytes, excluding geometry, textures and uniform buffers.
    pub target_bytes: NonZeroU64,
}

fn same_selection(
    frame: u32,
    receiver: &CompactPlanarReceiver,
    candidate_frame: u32,
    candidate_receiver: &CompactPlanarReceiver,
) -> bool {
    frame == candidate_frame && receiver == candidate_receiver
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompactPlanarOptics {
    pub world_from_view: Transform,
    pub clip_from_view: Mat4,
    pub exposure: f32,
}

impl CompactPlanarOptics {
    /// Compute the reciprocal writer and sampler optics from the current main lens.
    pub fn current(
        eye: &ExtractedView,
        camera: &ExtractedCamera,
        projection: &Projection,
        plane_height: f32,
    ) -> Option<Self> {
        let Projection::Perspective(projection) = projection else {
            return None;
        };
        let eye_pose = eye.world_from_view.compute_transform();
        let distance = eye_pose.translation.y - plane_height;
        if eye.invert_culling
            || eye.clip_from_world.is_some()
            || projection.get_clip_from_view() != eye.clip_from_view
            || !eye_pose.scale.abs_diff_eq(Vec3::ONE, 1e-4)
            || !distance.is_finite()
            || distance <= projection.near
            || distance >= projection.far
            || !camera.exposure.is_finite()
            || camera.exposure <= 0.0
        {
            return None;
        }
        // A right-handed reflected basis includes the texture's horizontal reversal.
        let reflect = |v: Vec3| Vec3::new(v.x, -v.y, v.z);
        let world_from_view = Transform::from_xyz(
            eye_pose.translation.x,
            plane_height - distance,
            eye_pose.translation.z,
        )
        .looking_to(reflect(*eye_pose.forward()), reflect(*eye_pose.up()));
        let normal = world_from_view.rotation.inverse() * Vec3::Y;
        let tan = (projection.fov * 0.5).tan();
        if normal.x.abs() * tan * projection.aspect_ratio + normal.y.abs() * tan - normal.z <= 1e-5
        {
            return None;
        }
        let mut mirror = projection.clone();
        mirror.near = distance;
        mirror.near_clip_plane = normal.extend(-distance);
        let clip_from_view = mirror.get_clip_from_view();
        (clip_from_view.is_finite() && world_from_view.translation.is_finite()).then_some(Self {
            world_from_view,
            clip_from_view,
            exposure: camera.exposure,
        })
    }

    fn uniform(&self, eye: &ExtractedView, size: UVec2, frame_count: u32) -> ViewUniform {
        let world_from_view = self.world_from_view.to_matrix();
        let view_from_world = world_from_view.inverse();
        let view_from_clip = self.clip_from_view.inverse();
        let clip_from_world = self.clip_from_view * view_from_world;
        let viewport = Vec4::new(0.0, 0.0, size.x as f32, size.y as f32);
        ViewUniform {
            clip_from_world,
            unjittered_clip_from_world: clip_from_world,
            world_from_clip: world_from_view * view_from_clip,
            world_from_view,
            view_from_world,
            clip_from_view: self.clip_from_view,
            view_from_clip,
            world_position: self.world_from_view.translation,
            exposure: self.exposure,
            viewport,
            main_pass_viewport: viewport,
            frustum: [Vec4::ZERO; 6],
            lod_view_world_position: self.world_from_view.translation,
            color_grading: eye.color_grading.clone().into(),
            mip_bias: 0.0,
            frame_count,
        }
    }
}

pub enum CompactPlanarMaterial {
    Untextured,
    /// Fully resident base RGBA with its authored sampler and optional mask cutoff.
    /// The texture's GPU format controls sRGB decoding.
    Textured {
        image: GpuImage,
        alpha_cutoff: Option<f32>,
    },
}

pub struct CompactPlanarDraw {
    pub indices: Range<u32>,
    pub base_vertex: i32,
    pub instances: Range<u32>,
    pub material: CompactPlanarMaterial,
}

/// Immutable donor buffers. Each vertex is local position (f32x3), scene-linear
/// illumination/tint (f32x3), and UV0 (f32x2). Each instance is three vec4 rows
/// of world-from-local followed by an RGB illumination scale (vec4, w reserved).
/// World-space terrain can share one identity instance with unit scale. Draw
/// ranges refer to a Uint32 triangle list with CCW fronts and back-face culling.
/// Authored two-sided cards supply both windings. The producer validates every
/// index with its draw's base vertex before uploading the buffers.
pub struct CompactPlanarGeometry {
    pub vertices: Buffer,
    pub indices: Buffer,
    pub instances: Buffer,
    pub draws: Box<[CompactPlanarDraw]>,
}

/// Publish on the extracted main eye in [`PublishCompactPlanarDonor`]. The packet
/// owns current ready geometry and materials; a pending or incomplete writer must
/// be withheld. The producer owns the shading and content generation proof.
#[derive(Component)]
pub struct PreparedCompactPlanarDonor {
    pub frame: u32,
    pub receiver: CompactPlanarReceiver,
    pub optics: CompactPlanarOptics,
    pub geometry: Arc<CompactPlanarGeometry>,
}

/// Render-world producers may publish a current packet here after preparing its GPU assets.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, SystemSet)]
pub struct PublishCompactPlanarDonor;

/// The compact color/depth writer in the owning eye's `Core3d` schedule.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, SystemSet)]
pub struct CompactPlanarDonorPass;

/// Install the compact donor writer for an explicitly selected water receiver.
pub fn install_compact_planar(app: &mut App) {
    embedded_asset!(app, "compact_planar.wesl");
    app.add_plugins(ExtractComponentPlugin::<CompactPlanarReceiver>::default());
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        render
            .configure_sets(
                Render,
                PublishCompactPlanarDonor
                    .in_set(RenderSystems::PrepareBindGroups)
                    .after(bevy_render::material_bind_groups::prepare_material_bind_groups),
            )
            .init_resource::<CompactState>()
            .add_systems(RenderStartup, reset_targets)
            .add_systems(
                Render,
                reclaim_targets
                    .in_set(RenderSystems::PrepareBindGroups)
                    .before(PublishCompactPlanarDonor),
            )
            .add_systems(Render, fence_targets.in_set(RenderSystems::Cleanup))
            .add_systems(
                Render,
                prepare
                    .in_set(RenderSystems::PrepareBindGroups)
                    .after(PublishCompactPlanarDonor)
                    .before(crate::prepare_mesh_view_bind_groups),
            )
            .add_systems(
                Core3d,
                record
                    .in_set(CompactPlanarDonorPass)
                    .after(OpaqueSnapshotPass)
                    .before(crate::main_transmissive_pass_3d)
                    .before(main_transparent_pass_3d)
                    .in_set(Core3dSystems::MainPass),
            );
    }
}

struct CompactPipeline {
    id: CachedRenderPipelineId,
    view: BindGroupLayoutDescriptor,
    material: BindGroupLayoutDescriptor,
}

impl CompactPipeline {
    fn queue(cache: &PipelineCache, assets: &AssetServer) -> Self {
        let view = BindGroupLayoutDescriptor::new(
            "compact planar optics",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::VERTEX_FRAGMENT,
                (uniform_buffer::<ViewUniform>(false),),
            ),
        );
        let material = BindGroupLayoutDescriptor::new(
            "compact planar material",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::FRAGMENT,
                (
                    texture_2d(TextureSampleType::Float { filterable: true }),
                    sampler(SamplerBindingType::Filtering),
                    uniform_buffer::<f32>(false),
                ),
            ),
        );
        let shader = assets.load("embedded://bevy_pbr/opaque_snapshot/compact_planar.wesl");
        let mut instances = VertexBufferLayout::from_vertex_formats(
            VertexStepMode::Instance,
            [VertexFormat::Float32x4; 4],
        );
        for attribute in &mut instances.attributes {
            attribute.shader_location += 3;
        }
        let id = cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("compact planar donor".into()),
            layout: vec![view.clone(), material.clone()],
            vertex: VertexState {
                shader: shader.clone(),
                buffers: vec![
                    VertexBufferLayout::from_vertex_formats(
                        VertexStepMode::Vertex,
                        [
                            VertexFormat::Float32x3,
                            VertexFormat::Float32x3,
                            VertexFormat::Float32x2,
                        ],
                    ),
                    instances,
                ],
                ..Default::default()
            },
            fragment: Some(FragmentState {
                shader,
                targets: vec![Some(ColorTargetState {
                    format: TextureFormat::Rgba16Float,
                    blend: None,
                    write_mask: ColorWrites::ALL,
                })],
                ..Default::default()
            }),
            primitive: PrimitiveState {
                front_face: FrontFace::Ccw,
                cull_mode: Some(Face::Back),
                ..Default::default()
            },
            depth_stencil: Some(DepthStencilState {
                format: TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(CompareFunction::GreaterEqual),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            ..Default::default()
        });
        Self { id, view, material }
    }

    fn bind_material(
        device: &RenderDevice,
        layout: &BindGroupLayout,
        image: &GpuImage,
        cutoff: &UniformBuffer<f32>,
    ) -> Option<BindGroup> {
        Some(device.create_bind_group(
            "compact planar material",
            layout,
            &BindGroupEntries::sequential((&image.texture_view, &image.sampler, cutoff.binding()?)),
        ))
    }
}

#[derive(Component)]
pub struct CompactPlanarTarget {
    size: UVec2,
    color_texture: Texture,
    color: TextureView,
    depth: TextureView,
    uniform: UniformBuffer<ViewUniform>,
    view_bind: BindGroup,
    geometry: Option<BoundGeometry>,
    active: Option<ActiveDonor>,
    held: Option<HeldContent>,
    allocation: Option<DedicatedGpuReservation>,
}

/// Enables exact reuse of an already submitted compact donor image.
#[derive(Resource, Default, Debug)]
pub struct CompactPlanarHeldReuse;

#[derive(PartialEq)]
struct HeldKey {
    receiver: CompactPlanarReceiver,
    plane: u32,
    view: [u32; 16],
    projection: [u32; 16],
    exposure: u32,
    pipeline: RenderPipelineId,
}

impl HeldKey {
    fn new(
        receiver: &CompactPlanarReceiver,
        optics: &CompactPlanarOptics,
        pipeline: RenderPipelineId,
    ) -> Self {
        // The writer uses unjittered optics, exposure and immutable geometry.
        // Water applies its current wave and sampling inputs downstream.
        Self {
            receiver: *receiver,
            plane: receiver.plane_height.to_bits(),
            view: optics
                .world_from_view
                .to_matrix()
                .to_cols_array()
                .map(f32::to_bits),
            projection: optics.clip_from_view.to_cols_array().map(f32::to_bits),
            exposure: optics.exposure.to_bits(),
            pipeline,
        }
    }
}

struct HeldContent {
    key: HeldKey,
    writer_frame: AtomicU64,
    complete: Arc<AtomicBool>,
    reuse_reported: AtomicBool,
}

impl HeldContent {
    fn new(key: HeldKey) -> Self {
        Self {
            key,
            writer_frame: AtomicU64::new(0),
            complete: Arc::new(AtomicBool::new(false)),
            reuse_reported: AtomicBool::new(false),
        }
    }

    fn matching_or_new(old: &mut Option<Self>, key: Option<HeldKey>) {
        if old.as_ref().map(|content| &content.key) != key.as_ref() {
            *old = key.map(Self::new);
        }
    }

    fn completed_writer(&self) -> Option<u64> {
        self.complete
            .load(Ordering::Acquire)
            .then(|| self.writer_frame.load(Ordering::Acquire) - 1)
    }

    fn watch_writer(&self, frame: u32, ctx: &mut RenderContext) {
        // Matching writes in flight run on the same queue with identical
        // inputs. Keep the first actual writer until the key changes.
        if self
            .writer_frame
            .compare_exchange(0, u64::from(frame) + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let complete = self.complete.clone();
            ctx.command_encoder()
                .on_submitted_work_done(move || complete.store(true, Ordering::Release));
        }
    }
}

struct BoundGeometry {
    geometry: Arc<CompactPlanarGeometry>,
    materials: Vec<BindGroup>,
    _allocation: Option<DedicatedGpuReservation>,
}

struct ActiveDonor {
    frame: u32,
    receiver: CompactPlanarReceiver,
    pipeline: RenderPipeline,
}

impl CompactPlanarTarget {
    /// Current RGBA16F donor output for readers ordered after [`CompactPlanarDonorPass`].
    pub fn texture(&self, frame: u32, receiver: &CompactPlanarReceiver) -> Option<&Texture> {
        self.current(frame, receiver)?;
        Some(&self.color_texture)
    }

    fn current(
        &self,
        frame: u32,
        receiver: &CompactPlanarReceiver,
    ) -> Option<(&ActiveDonor, &BoundGeometry)> {
        let active = self
            .active
            .as_ref()
            .filter(|active| same_selection(frame, receiver, active.frame, &active.receiver))?;
        Some((active, self.geometry.as_ref()?))
    }

    pub(crate) fn binding(
        &self,
        frame: u32,
        receiver: &CompactPlanarReceiver,
    ) -> Option<(&TextureView, BindingResource<'_>)> {
        self.current(frame, receiver)?;
        Some((&self.color, self.uniform.binding()?))
    }

    fn park(&mut self) {
        self.active = None;
        self.held = None;
    }
}

fn target_extent(size: UVec2, grant: u64, max_dimension: u32) -> Option<Extent3d> {
    if size.min_element() == 0 || size.max_element() > max_dimension {
        return None;
    }
    (attachment_bytes(size)? <= grant).then_some(Extent3d {
        width: size.x,
        height: size.y,
        depth_or_array_layers: 1,
    })
}

fn attachment_bytes(size: UVec2) -> Option<u64> {
    u64::from(size.x)
        .checked_mul(u64::from(size.y))?
        .checked_mul(12)
}

fn target_backing_bytes(size: UVec2) -> Option<u64> {
    attachment_bytes(size)?.checked_add(ViewUniform::min_size().get())
}

fn geometry_ready(geometry: &CompactPlanarGeometry, device: &RenderDevice) -> bool {
    let indices = geometry.indices.size();
    let instances = geometry.instances.size();
    if geometry.vertices.size() == 0
        || geometry.vertices.size() % 32 != 0
        || !geometry.vertices.usage().contains(BufferUsages::VERTEX)
        || indices % 4 != 0
        || !geometry.indices.usage().contains(BufferUsages::INDEX)
        || instances % 64 != 0
        || !geometry.instances.usage().contains(BufferUsages::VERTEX)
        || geometry.draws.is_empty()
    {
        return false;
    }
    geometry.draws.iter().all(|draw| {
        let range = &draw.indices;
        range.start < range.end
            && range.start % 3 == 0
            && range.end % 3 == 0
            && u64::from(range.end) * 4 <= indices
            && u64::try_from(draw.base_vertex)
                .is_ok_and(|base| base * 32 < geometry.vertices.size())
            && draw.instances.start < draw.instances.end
            && u64::from(draw.instances.end) * 64 <= instances
            && match &draw.material {
                CompactPlanarMaterial::Untextured => true,
                CompactPlanarMaterial::Textured {
                    image,
                    alpha_cutoff,
                } => {
                    let descriptor = &image.texture_descriptor;
                    let view = image.texture_view_descriptor.as_ref();
                    let format = view
                        .and_then(|view| view.format)
                        .unwrap_or(descriptor.format);
                    image.had_data
                        && descriptor.dimension == TextureDimension::D2
                        && descriptor.size.depth_or_array_layers == 1
                        && descriptor.sample_count == 1
                        && descriptor.usage.contains(TextureUsages::TEXTURE_BINDING)
                        && view
                            .and_then(|view| view.dimension)
                            .is_none_or(|dim| dim == TextureViewDimension::D2)
                        && view
                            .and_then(|view| view.usage)
                            .is_none_or(|usage| usage.contains(TextureUsages::TEXTURE_BINDING))
                        && format.sample_type(None, Some(device.features()))
                            == Some(TextureSampleType::Float { filterable: true })
                        && alpha_cutoff.is_none_or(|cutoff| {
                            (0.0..=1.0).contains(&cutoff) && format.components() == 4
                        })
                }
            }
    })
}

type CompactPlanarEye = (
    Entity,
    &'static CompactPlanarReceiver,
    Option<&'static OpaqueSnapshot>,
    Option<&'static SnapshotTexture>,
    &'static ExtractedCamera,
    &'static ExtractedView,
    &'static Projection,
    &'static Msaa,
    Option<&'static PreparedCompactPlanarDonor>,
    Option<&'static mut CompactPlanarTarget>,
);

fn current_eye_optics(
    receiver: &CompactPlanarReceiver,
    camera: &ExtractedCamera,
    eye: &ExtractedView,
    projection: &Projection,
    msaa: Msaa,
    screen: Option<(&OpaqueSnapshot, &SnapshotTexture)>,
) -> Option<CompactPlanarOptics> {
    if !camera.hdr
        || msaa != Msaa::Off
        || eye.retained_view_entity.main_entity.id() != receiver.eye
        || eye.retained_view_entity.auxiliary_entity.is_some()
        || eye.retained_view_entity.subview_index != 0
        || eye_target(camera) != Some(receiver.eye_target)
        || receiver.size.cmpgt(eye.viewport.zw()).any()
        // SSR state on this same eye has its own revision. It is optional and
        // independent from the compact writer's room/placement generation.
        || screen.is_some_and(|(settings, texture)| {
            settings.space_revision != texture.revision || texture.divisor != 2
        })
    {
        return None;
    }
    CompactPlanarOptics::current(eye, camera, projection, receiver.plane_height)
}

#[derive(Default)]
struct TargetRetirements(BTreeMap<Entity, Arc<AtomicBool>>);

impl TargetRetirements {
    fn retire(&mut self, entity: Entity, commands: &mut Commands, queue: &RenderQueue) {
        commands
            .entity(entity)
            .remove::<(CompactPlanarTarget, crate::MeshViewBindGroup)>();
        let ready = Arc::new(AtomicBool::new(false));
        self.0.insert(entity, ready.clone());
        queue.on_submitted_work_done(move || ready.store(true, Ordering::Release));
    }

    fn release_completed(&mut self) {
        self.0.retain(|_, ready| !ready.load(Ordering::Acquire));
    }
}

#[derive(Resource, Default)]
struct CompactState {
    pipeline: Option<CompactPipeline>,
    retiring: TargetRetirements,
}

fn reset_targets(
    mut commands: Commands,
    mut state: ResMut<CompactState>,
    views: Query<Entity, With<CompactPlanarTarget>>,
) {
    *state = CompactState::default();
    for eye in &views {
        commands
            .entity(eye)
            .remove::<(CompactPlanarTarget, crate::MeshViewBindGroup)>();
    }
}

fn reclaim_targets(
    mut commands: Commands,
    memory: Option<Res<ReflectionMemory>>,
    mut views: Query<(Entity, &mut CompactPlanarTarget)>,
) {
    let Some(memory) = memory else { return };
    if memory.0.pressure() == 0 {
        return;
    }
    // Optional compact attachments yield before rebuilding cooked donor data.
    for (entity, mut target) in &mut views {
        target.park();
        target.geometry = None;
        if let Some(allocation) = target.allocation.take() {
            trace!(texture = ?target.color_texture.id(), bytes = allocation.bytes(),
                "retire compact planar target under pressure");
            drop(allocation);
            commands
                .entity(entity)
                .remove::<(CompactPlanarTarget, crate::MeshViewBindGroup)>();
        }
        if memory.0.pressure() == 0 {
            break;
        }
    }
}

fn fence_targets(memory: Option<Res<ReflectionMemory>>, queue: Res<RenderQueue>) {
    if let Some(memory) = memory {
        memory.0.fence_retired(&queue);
    }
}

fn prepare(
    mut commands: Commands,
    frame: Res<FrameCount>,
    cache: Res<PipelineCache>,
    assets: Res<AssetServer>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    fallback: Res<FallbackImage>,
    mut state: ResMut<CompactState>,
    mut eyes: Query<CompactPlanarEye>,
    mut parked: Query<(Entity, &mut CompactPlanarTarget), Without<CompactPlanarReceiver>>,
    requested: Query<Entity, With<CompactPlanarReceiver>>,
    packets: Query<Entity, With<PreparedCompactPlanarDonor>>,
    reuse_held: Option<Res<CompactPlanarHeldReuse>>,
    memory: Option<Res<ReflectionMemory>>,
) {
    let CompactState { pipeline, retiring } = &mut *state;
    retiring.release_completed();
    for entity in &requested {
        // The upcoming bind-group preparation must publish for this frame. If
        // its other dependencies are missing, water must not use the old group.
        commands.entity(entity).remove::<crate::MeshViewBindGroup>();
    }
    for (entity, mut target) in &mut parked {
        if memory.is_none() {
            retiring.retire(entity, &mut commands, &queue);
            continue;
        }
        if target.active.is_some() {
            commands.entity(entity).remove::<crate::MeshViewBindGroup>();
        }
        target.park();
    }
    // The frozen target owns selected handles after this system. Withholding a
    // packet on later frames leaves no old ready component on the render eye.
    for entity in &packets {
        commands
            .entity(entity)
            .remove::<PreparedCompactPlanarDonor>();
    }
    for (
        entity,
        receiver,
        snapshot,
        screen_texture,
        camera,
        eye,
        projection,
        msaa,
        prepared,
        mut target,
    ) in &mut eyes
    {
        if retiring.0.contains_key(&entity) {
            continue;
        }
        if let Some(target) = &mut target {
            target.active = None;
        }
        let extent = target_extent(
            receiver.size,
            receiver.target_bytes.get(),
            device.limits().max_texture_dimension_2d,
        );
        if target
            .as_ref()
            .is_some_and(|target| extent.is_none() || target.size != receiver.size)
        {
            // A managed replacement can use independent shared headroom
            // while the withdrawn pair still carries its retirement charge.
            if memory.is_some() {
                commands.entity(entity).remove::<CompactPlanarTarget>();
            } else {
                retiring.retire(entity, &mut commands, &queue);
            }
            continue;
        }
        let optics = current_eye_optics(
            receiver,
            camera,
            eye,
            projection,
            *msaa,
            snapshot.zip(screen_texture),
        );
        let ready = extent
            .zip(optics)
            .zip(prepared)
            .filter(|((_, optics), candidate)| {
                same_selection(frame.0, receiver, candidate.frame, &candidate.receiver)
                    && candidate.optics == *optics
            });
        let Some(((extent, optics), prepared)) = ready else {
            if let Some(target) = &mut target {
                target.park();
            }
            continue;
        };
        let pipeline = pipeline.get_or_insert_with(|| CompactPipeline::queue(&cache, &assets));
        let Some(render_pipeline) = cache.get_render_pipeline(pipeline.id) else {
            if let Some(target) = &mut target {
                target.park();
            }
            continue;
        };
        let active = ActiveDonor {
            frame: frame.0,
            receiver: *receiver,
            pipeline: render_pipeline.clone(),
        };
        let held = reuse_held
            .as_ref()
            .map(|_| HeldKey::new(receiver, &optics, render_pipeline.id()));
        let uniform = optics.uniform(eye, receiver.size, frame.0);
        if let Some(target) = &mut target
            && target
                .geometry
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(&old.geometry, &prepared.geometry))
        {
            target.uniform.set(uniform);
            target.uniform.write_buffer(&device, &queue);
            HeldContent::matching_or_new(&mut target.held, held);
            target.active = Some(active);
            continue;
        }
        if !geometry_ready(&prepared.geometry, &device) {
            if let Some(target) = &mut target {
                target.park();
            }
            continue;
        }
        let mut allocation = if target.is_none() {
            let Some(bytes) = target_backing_bytes(receiver.size) else {
                continue;
            };
            let Some(allocation) = ReflectionMemory::reserve(memory.as_deref(), bytes) else {
                continue;
            };
            allocation
        } else {
            None
        };
        let Some(geometry) = bind_geometry(
            &device,
            &queue,
            &cache.get_bind_group_layout(&pipeline.material),
            &fallback.d2,
            &prepared.geometry,
            memory.as_deref(),
        ) else {
            if let Some(target) = &mut target {
                target.park();
            }
            continue;
        };
        if let Some(target) = &mut target {
            target.uniform.set(uniform);
            target.uniform.write_buffer(&device, &queue);
            target.geometry = Some(geometry);
            target.held = held.map(HeldContent::new);
            target.active = Some(active);
            continue;
        }
        if let Some(allocation) = &mut allocation {
            allocation.begin_allocation();
        }
        let color_texture =
            snapshot_texture(&device, extent, "compact planar HDR and linear depth");
        let color = color_texture.create_view(&Default::default());
        let depth_texture = device.create_texture(&TextureDescriptor {
            label: Some("compact planar reverse-Z depth"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Depth32Float,
            usage: TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let depth = depth_texture.create_view(&Default::default());
        let mut uniform = UniformBuffer::from(uniform);
        uniform.write_buffer(&device, &queue);
        let binding = uniform.binding().expect("uploaded compact optics uniform");
        let view_bind = device.create_bind_group(
            "compact planar optics",
            &cache.get_bind_group_layout(&pipeline.view),
            &BindGroupEntries::sequential((binding,)),
        );
        if let Some(allocation) = &mut allocation {
            let color = color_texture.clone();
            let uniform = uniform.buffer().expect("bound compact optics").clone();
            debug_assert_eq!(uniform.size(), ViewUniform::min_size().get());
            allocation.destroy_after_use(move || {
                color.destroy();
                depth_texture.destroy();
                uniform.destroy();
            });
            allocation.confirm();
            trace!(texture = ?color_texture.id(), bytes = allocation.bytes(), "admit compact planar target");
        }
        commands.entity(entity).insert(CompactPlanarTarget {
            size: receiver.size,
            color_texture,
            color,
            depth,
            uniform,
            view_bind,
            geometry: Some(geometry),
            active: Some(active),
            held: held.map(HeldContent::new),
            allocation,
        });
    }
}

fn bind_geometry(
    device: &RenderDevice,
    queue: &RenderQueue,
    layout: &BindGroupLayout,
    fallback: &GpuImage,
    geometry: &Arc<CompactPlanarGeometry>,
    memory: Option<&ReflectionMemory>,
) -> Option<BoundGeometry> {
    let input = |draw: &CompactPlanarDraw| match &draw.material {
        CompactPlanarMaterial::Untextured => -1.0,
        CompactPlanarMaterial::Textured { alpha_cutoff, .. } => alpha_cutoff.unwrap_or(-1.0),
    };
    // Each cutoff value is immutable for this geometry. Reuse one uniform
    // across draw binds, including the terrain and opaque albedo fallback.
    let mut cutoffs = BTreeMap::new();
    for draw in &geometry.draws {
        let cutoff = input(draw);
        cutoffs
            .entry(cutoff.to_bits())
            .or_insert_with(|| UniformBuffer::from(cutoff));
    }
    let bytes = (cutoffs.len() as u64).checked_mul(f32::min_size().get())?;
    let mut allocation = ReflectionMemory::reserve(memory, bytes)?;
    if let Some(allocation) = &mut allocation {
        allocation.begin_allocation();
    }
    for uniform in cutoffs.values_mut() {
        uniform.write_buffer(device, queue);
    }
    if let Some(allocation) = &mut allocation {
        let buffers: Vec<_> = cutoffs
            .values()
            .filter_map(|uniform| uniform.buffer().cloned())
            .collect();
        allocation.destroy_after_use(move || {
            for buffer in buffers {
                buffer.destroy();
            }
        });
        allocation.confirm();
    }
    let mut white = None;
    let materials = geometry
        .draws
        .iter()
        .map(|draw| {
            let cutoff = cutoffs.get(&input(draw).to_bits())?;
            match &draw.material {
                CompactPlanarMaterial::Untextured => {
                    if white.is_none() {
                        white = CompactPipeline::bind_material(device, layout, fallback, cutoff);
                    }
                    white.clone()
                }
                CompactPlanarMaterial::Textured { image, .. } => {
                    CompactPipeline::bind_material(device, layout, image, cutoff)
                }
            }
        })
        .collect::<Option<Vec<_>>>()?;
    Some(BoundGeometry {
        geometry: geometry.clone(),
        materials,
        _allocation: allocation,
    })
}

fn record(
    view: ViewQuery<(&CompactPlanarReceiver, &CompactPlanarTarget)>,
    frame: Res<FrameCount>,
    mut ctx: RenderContext,
) {
    let (receiver, target) = view.into_inner();
    let Some((active, bound)) = target.current(frame.0, receiver) else {
        return;
    };
    if let Some((held, writer)) = target
        .held
        .as_ref()
        .and_then(|held| Some((held, held.completed_writer()?)))
    {
        if !held.reuse_reported.swap(true, Ordering::Relaxed) {
            tracing::info!(app_frame = frame.0, writer, eye = receiver.eye.to_bits(),
                target = ?target.color_texture.id(), "compact held image reused");
        }
        return;
    }
    let diagnostics = ctx.diagnostic_recorder();
    let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
        label: Some("compact planar donor"),
        color_attachments: &[Some(RenderPassColorAttachment {
            view: &target.color,
            depth_slice: None,
            resolve_target: None,
            ops: Operations {
                load: LoadOp::Clear(Default::default()),
                store: StoreOp::Store,
            },
        })],
        depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
            view: &target.depth,
            depth_ops: Some(Operations {
                load: LoadOp::Clear(0.0),
                store: StoreOp::Discard,
            }),
            stencil_ops: None,
        }),
        ..Default::default()
    });
    let mut span = diagnostics.as_deref().map(|recorder| {
        recorder.camera_job(
            &mut pass,
            "compact_planar_donor",
            RawGpuView {
                role: "compact_planar_donor",
                camera: active.receiver.eye.to_bits(),
                eye: Some(active.receiver.eye.to_bits()),
                generation: Some(active.receiver.source_generation.get()),
            },
        )
    });
    pass.set_render_pipeline(&active.pipeline);
    pass.set_bind_group(0, &target.view_bind, &[]);
    pass.set_vertex_buffer(0, bound.geometry.vertices.slice(..));
    pass.set_vertex_buffer(1, bound.geometry.instances.slice(..));
    pass.set_index_buffer(bound.geometry.indices.slice(..), IndexFormat::Uint32);
    for (draw, material) in bound.geometry.draws.iter().zip(&bound.materials) {
        pass.set_bind_group(1, material, &[]);
        pass.draw_indexed(
            draw.indices.clone(),
            draw.base_vertex,
            draw.instances.clone(),
        );
    }
    if let Some(span) = span.take() {
        span.end(&mut pass);
    }
    drop(span);
    drop(pass);
    if let Some(held) = &target.held {
        held.watch_writer(frame.0, &mut ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_camera::{Camera, PerspectiveProjection, RenderTarget};
    use bevy_ecs::schedule::ScheduleLabel;
    use bevy_math::UVec4;
    use bevy_render::view::RetainedViewEntity;

    fn receiver(eye: Entity, room: Entity) -> CompactPlanarReceiver {
        CompactPlanarReceiver {
            eye,
            eye_target: WaterEyeTarget::Window(eye),
            room,
            space_revision: 2,
            source_generation: NonZeroU64::MIN,
            shade_generation: NonZeroU64::MIN,
            plane_height: 0.0,
            size: UVec2::new(128, 64),
            target_bytes: NonZeroU64::new(128 * 64 * 12).unwrap(),
        }
    }

    #[test]
    fn completed_writer_belongs_only_to_identical_donor_inputs() {
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let room = world.spawn_empty().id();
        let mut receiver = receiver(eye, room);
        let optics = CompactPlanarOptics {
            world_from_view: Transform::IDENTITY,
            clip_from_view: Mat4::IDENTITY,
            exposure: 1.0,
        };
        let pipeline = RenderPipelineId::new();
        let mut held = Some(HeldContent::new(HeldKey::new(&receiver, &optics, pipeline)));
        let prior = held.as_ref().unwrap();
        prior.writer_frame.store(42, Ordering::Release);
        let completion = prior.complete.clone();
        assert_eq!(prior.completed_writer(), None);
        HeldContent::matching_or_new(&mut held, Some(HeldKey::new(&receiver, &optics, pipeline)));
        completion.store(true, Ordering::Release);
        assert_eq!(held.as_ref().unwrap().completed_writer(), Some(41));

        receiver.shade_generation = NonZeroU64::new(2).unwrap();
        HeldContent::matching_or_new(&mut held, Some(HeldKey::new(&receiver, &optics, pipeline)));
        assert_eq!(held.unwrap().completed_writer(), None);
    }

    #[test]
    fn compact_targets_require_joint_color_and_depth_capacity() {
        let size = UVec2::new(128, 64);
        let bytes = 128 * 64 * 12;
        assert_eq!(
            target_backing_bytes(size),
            Some(bytes + ViewUniform::min_size().get())
        );
        assert!(target_extent(size, bytes, 128).is_some());
        assert!(target_extent(size, bytes - 1, 128).is_none());
        assert!(target_extent(size, bytes, 127).is_none());
        assert!(target_extent(UVec2::ZERO, bytes, 128).is_none());
    }

    #[test]
    fn active_and_parked_target_queries_are_disjoint() {
        let mut schedule = Schedule::default();
        schedule.add_systems(prepare);
        schedule.initialize(&mut World::new()).unwrap();
    }

    #[test]
    fn compact_selection_rejects_prior_frame_or_changed_content_and_shade() {
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let room = world.spawn_empty().id();
        let receiver = receiver(eye, room);
        assert!(same_selection(5, &receiver, 5, &receiver));
        assert!(!same_selection(5, &receiver, 4, &receiver));
        assert!(!same_selection(
            5,
            &receiver,
            5,
            &CompactPlanarReceiver {
                source_generation: NonZeroU64::new(2).unwrap(),
                ..receiver
            }
        ));
        assert!(!same_selection(
            5,
            &receiver,
            5,
            &CompactPlanarReceiver {
                shade_generation: NonZeroU64::new(2).unwrap(),
                ..receiver
            }
        ));
    }

    #[test]
    fn compact_eye_query_and_optics_work_with_ssr_off() {
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let room = world.spawn_empty().id();
        let receiver = receiver(eye, room);
        let projection = PerspectiveProjection::default();
        let defaults = Camera::default();
        world.entity_mut(eye).insert((
            receiver,
            Msaa::Off,
            ExtractedCamera {
                target: RenderTarget::default().normalize(Some(eye)),
                physical_viewport_size: Some(UVec2::new(256, 128)),
                physical_target_size: Some(UVec2::new(256, 128)),
                viewport: None,
                schedule: Core3d.intern(),
                order: 0,
                output_mode: defaults.output_mode,
                msaa_writeback: defaults.msaa_writeback,
                clear_color: defaults.clear_color,
                sorted_camera_index_for_target: 0,
                exposure: 1.0,
                hdr: true,
            },
            ExtractedView {
                retained_view_entity: RetainedViewEntity::new(eye.into(), None, 0),
                clip_from_view: projection.get_clip_from_view(),
                clip_from_world: None,
                world_from_view: Transform::from_xyz(0.0, 10.0, 0.0).into(),
                target_format: TextureFormat::Rgba16Float,
                viewport: UVec4::new(0, 0, 256, 128),
                color_grading: Default::default(),
                invert_culling: false,
            },
            Projection::Perspective(projection),
        ));
        let mut query = world.query::<CompactPlanarEye>();
        let (_, receiver, snapshot, texture, camera, view, projection, msaa, _, _) =
            query.single_mut(&mut world).unwrap();
        assert!(snapshot.is_none() && texture.is_none());
        let optics = current_eye_optics(
            receiver,
            camera,
            view,
            projection,
            *msaa,
            snapshot.zip(texture),
        )
        .unwrap();
        assert_eq!(optics.world_from_view.translation.y, -10.0);
        let other_target = CompactPlanarReceiver {
            eye_target: WaterEyeTarget::Window(room),
            ..*receiver
        };
        assert!(current_eye_optics(&other_target, camera, view, projection, *msaa, None).is_none());
    }

    #[test]
    fn target_retirement_releases_only_completed_queue_readers() {
        let mut world = World::new();
        let pending = world.spawn_empty().id();
        let complete = world.spawn_empty().id();
        let mut retiring = TargetRetirements::default();
        retiring.0.insert(pending, Arc::new(AtomicBool::new(false)));
        retiring.0.insert(complete, Arc::new(AtomicBool::new(true)));
        retiring.release_completed();
        assert!(retiring.0.contains_key(&pending));
        assert!(!retiring.0.contains_key(&complete));
    }
}
