//! Hardware direct-light visibility shares the TLAS and the physical hit metadata built for GI.
//! The pilot only admits exact LOD0 opaque page draws with no terrain or uncertified primitives.
mod cost;
pub(crate) mod proof;
use super::{Job, Owner, view::Published};
use bevy::prelude::*;
use mundus_world::{Bounds, Sun};
use serde::Deserialize;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug, Deserialize, Resource)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    /// Width and height in native receiver pixels, centered in the main eye.
    pub region_pixels: [u32; 2],
    /// Maximum storage for the per-view segment results, including their header.
    pub output_bytes: u64,
    /// CPU time available to reject unguarded raster casters on this sun's layers.
    pub audit_budget_us: std::num::NonZeroU32,
    /// Per-frame pilot admission, expressed in microseconds for the complete region.
    pub gpu_budget_us: std::num::NonZeroU32,
    pub estimated_ns_per_ray: std::num::NonZeroU32,
    pub estimated_ns_per_unknown_box: std::num::NonZeroU32,
}
impl Settings {
    pub(super) fn bytes(self) -> Option<u64> {
        let [width, height] = self.region_pixels;
        let bytes = 32u64
            .checked_add(
                u64::from(width)
                    .checked_mul(u64::from(height))?
                    .checked_mul(4)?,
            )?
            .checked_next_multiple_of(16)?;
        (width != 0 && height != 0 && bytes <= self.output_bytes && bytes <= u64::from(u32::MAX))
            .then_some(bytes)
    }
    fn admits(&self, size: UVec2, boxes: u32) -> bool {
        let ray_ns = u64::from(self.estimated_ns_per_ray.get())
            + u64::from(self.estimated_ns_per_unknown_box.get()) * u64::from(boxes);
        u64::from(size.x)
            .checked_mul(u64::from(size.y))
            .and_then(|pixels| pixels.checked_mul(ray_ns))
            .is_some_and(|ns| ns <= u64::from(self.gpu_budget_us.get()) * 1000)
    }
}

pub(super) struct SegmentScene {
    owner: Owner,
    generation: u64,
    completed: Arc<AtomicBool>,
    pub(super) sun: Sun,
    pub(super) domain: Bounds,
    pub(super) world: Bounds,
    pub(super) tlas: wgpu::Tlas,
    pub(super) surfaces: wgpu::Buffer,
    pub(super) normals: wgpu::Buffer,
    pub(super) unknown: wgpu::Buffer,
    pub(super) unknown_count: u32,
}

#[derive(Resource, Default)]
pub(super) struct Scenes(Option<SegmentScene>);

impl Scenes {
    pub(super) fn stage(
        &mut self,
        encoder: &wgpu::CommandEncoder,
        job: &Job,
        tlas: wgpu::Tlas,
        surfaces: wgpu::Buffer,
        normals: wgpu::Buffer,
        unknown: wgpu::Buffer,
    ) {
        if !job.room.exact_shadow_pages || job.owner.draws.is_none() {
            return;
        }
        let completed = Arc::new(AtomicBool::new(false));
        let signal = completed.clone();
        encoder.on_submitted_work_done(move || signal.store(true, Ordering::Release));
        self.0 = Some(SegmentScene {
            generation: job.id,
            owner: job.owner.clone(),
            completed,
            sun: job.room.sun,
            domain: job.room.domain,
            world: job.room.world,
            tlas,
            surfaces,
            normals,
            unknown,
            // Direct-light coverage always preserves every unknown grass volume.
            unknown_count: job.room.unknown_count(false) as u32,
        });
    }
    pub(super) fn retire(&mut self, publication: &Published) {
        if self.0.as_ref().is_some_and(|s| !s.owns(publication)) {
            self.0 = None;
        }
    }
    fn ready(&self, publication: &Published, owner: &FrameOwner) -> Option<&SegmentScene> {
        self.0.as_ref().filter(|scene| {
            scene.owns(publication)
                && owner.accepts(&scene.owner, scene.generation, scene.sun, &scene.completed)
        })
    }
}
impl SegmentScene {
    fn owns(&self, publication: &Published) -> bool {
        owns(&self.owner, publication, self.generation)
    }
}

fn owns(owner: &Owner, publication: &Published, generation: u64) -> bool {
    publication.expected == Some(generation)
        && owner.draws.is_some()
        && owner.dispatch_current(publication, generation)
}

/// Snapshot from the very same extraction as the view and its light. A GPU
/// completion may arrive after this owner has withdrawn or crossed a portal.
#[derive(Resource, Default)]
struct FrameOwner(Option<Selection>, Option<Entity>);
struct Selection {
    generation: u64,
    pages: crate::stream::RayPageSet,
    space: String,
    revision: u64,
    crossing: u32,
    eye: Entity,
    sun: Entity,
    authored: Sun,
}
impl FrameOwner {
    fn accepts(&self, owner: &Owner, generation: u64, sun: Sun, completed: &AtomicBool) -> bool {
        completed.load(Ordering::Acquire)
            && self.1 == Some(owner.eye)
            && self.0.as_ref().is_some_and(|f| {
                f.generation == generation
                    && owner
                        .draws
                        .as_ref()
                        .is_some_and(|pages| pages.same(&f.pages))
                    && f.space == owner.space
                    && f.eye == owner.eye
                    && f.revision == owner.revision
                    && f.crossing == owner.crossing
                    && f.authored == sun
                    && sun.shadows
            })
    }
}

pub(super) fn install(app: &mut App, settings: Settings) {
    app.sub_app_mut(RenderApp)
        .insert_resource(settings)
        .init_resource::<Scenes>()
        .init_resource::<FrameOwner>()
        .add_systems(bevy::render::ExtractSchedule, extract_owner)
        .add_systems(RenderStartup, init_pipeline)
        .add_systems(
            Render,
            allocate
                .before(bevy::pbr::check_views_need_specialization)
                .in_set(RenderSystems::PrepareAssets),
        )
        .add_systems(RenderGraph, clear.before(camera_driver))
        .add_systems(
            Core3d,
            trace
                .after(Core3dSystems::Prepass)
                .before(Core3dSystems::MainPass),
        );
}

fn extract_owner(
    mut frame: ResMut<FrameOwner>,
    published: bevy::render::Extract<Res<Published>>,
    pilot: bevy::render::Extract<Res<crate::Pilot>>,
    stream: bevy::render::Extract<Res<crate::stream::Stream>>,
    eyes: bevy::render::Extract<
        Query<
            (Entity, &Camera, &bevy::camera::visibility::RenderLayers),
            With<crate::render::MainEye>,
        >,
    >,
    lights: bevy::render::Extract<super::exterior::RasterSun>,
    settings: Res<Settings>,
    rt: bevy::render::Extract<Res<super::Runtime>>,
    casters: bevy::render::Extract<
        Query<
            (
                Option<&bevy::camera::visibility::RenderLayers>,
                Option<&crate::stream::ray_draws::Guard>,
            ),
            (With<Mesh3d>, Without<bevy::light::NotShadowCaster>),
        >,
    >,
) {
    frame.1 = eyes.single().ok().map(|(e, _, _)| e);
    frame.0 = (|| {
        let generation = published.expected?;
        let drawn = rt.owner.as_ref()?.draws.as_ref()?;
        if rt.serial != generation || !drawn.current() {
            return None;
        }
        let (eye, camera, eye_layers) = eyes.single().ok()?;
        let (root, pages) = stream.placement_page_source(&pilot.space)?;
        let layers = stream.layers(&pilot.space);
        let entity = stream.room_sun(&pilot.space)?;
        let authored = pages.sun()?;
        if !camera.is_active
            || *eye_layers != layers.clone().with(0)
            || !lights.current(root, Some(authored), Some(entity), &layers)
            || !authored.shadows
        {
            return None;
        }
        // Page receipts cover selected immutable draws. A new unregistered caster
        // on this sun's layers can be outside the main frustum and still block it.
        let start = std::time::Instant::now();
        let deadline = std::time::Duration::from_micros(settings.audit_budget_us.get().into());
        let default_layers = bevy::camera::visibility::RenderLayers::default();
        if casters.iter().any(|(draw_layers, guard)| {
            start.elapsed() >= deadline
                || (draw_layers.unwrap_or(&default_layers).intersects(&layers)
                    && !guard.is_some_and(|g| g.admitted(drawn)))
        }) || start.elapsed() >= deadline
        {
            return None;
        }
        Some(Selection {
            generation,
            pages: drawn.clone(),
            space: pilot.space.clone(),
            revision: stream.room_revision(&pilot.space),
            crossing: pilot.crossings,
            eye,
            sun: entity,
            authored,
        })
    })();
}

use bevy::{
    camera::MainPassResolutionOverride,
    core_pipeline::{
        prepass::{DepthPrepass, ViewPrepassTextures},
        schedule::{Core3d, Core3dSystems, camera_driver},
    },
    ecs::entity::ContainsEntity,
    math::Vec4Swizzles,
    pbr::{DirectSunSegments, ExtractedDirectionalLight},
    render::{
        Render, RenderApp, RenderStartup, RenderSystems,
        diagnostic::RecordDiagnostics,
        render_resource::{BufferDescriptor, BufferUsages},
        renderer::{RenderAdapter, RenderContext, RenderDevice, RenderGraph, ViewQuery},
        sync_world::MainEntity,
        view::{ExtractedView, Msaa, ViewUniformOffset, ViewUniforms},
    },
};
use wgpu::util::DeviceExt;

#[derive(Resource)]
struct TracePipeline(wgpu::ComputePipeline);

fn init_pipeline(mut commands: Commands, device: Res<RenderDevice>, adapter: Res<RenderAdapter>) {
    if !super::device_support(&device, &adapter) {
        return;
    }
    let raw = device.wgpu_device();
    let shader = raw.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("opaque sun segment query"),
        source: wgpu::ShaderSource::Wgsl(include_str!("direct_sun.wgsl").into()),
    });
    commands.insert_resource(TracePipeline(raw.create_compute_pipeline(
        &wgpu::ComputePipelineDescriptor {
            label: Some("mundus.lighting/direct_sun/segments"),
            layout: None,
            module: &shader,
            entry_point: Some("trace"),
            compilation_options: Default::default(),
            cache: None,
        },
    )));
}

fn allocate(
    mut commands: Commands,
    device: Res<RenderDevice>,
    frame: Res<FrameOwner>,
    config: Res<Settings>,
    views: Query<(
        Entity,
        &ExtractedView,
        Option<&DirectSunSegments>,
        Has<DepthPrepass>,
        &Msaa,
    )>,
) {
    for (entity, view, existing, depth_prepass, msaa) in &views {
        let size = config.bytes().filter(|&n| {
            n <= device.limits().max_storage_buffer_binding_size
                && n <= device.limits().max_buffer_size
        });
        let eligible = depth_prepass
            && *msaa == Msaa::Off
            && frame.1 == Some(view.retained_view_entity.main_entity.id());
        match (eligible, size, existing) {
            (true, Some(bytes), None) => {
                let buffer = device.create_buffer(&BufferDescriptor {
                    label: Some("opaque sun segment pixel receipts"),
                    size: bytes,
                    usage: BufferUsages::STORAGE | BufferUsages::COPY_DST | BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                });
                commands.entity(entity).insert(DirectSunSegments(buffer));
            }
            (false, _, Some(_)) | (_, None, Some(_)) => {
                commands.entity(entity).remove::<DirectSunSegments>();
            }
            _ => {}
        }
    }
}

fn clear(views: Query<&DirectSunSegments>, mut context: RenderContext) {
    let recorder = context.diagnostic_recorder();
    let diagnostics = recorder.as_deref();
    for output in &views {
        // Clearing the header invalidates every old result even if this eye skips dispatch.
        let encoder = context.command_encoder();
        let span = diagnostics.time_span(encoder, "rt_sun_invalidate");
        encoder.clear_buffer(&output.0, 0, Some(32));
        span.end(encoder);
    }
}

#[allow(clippy::too_many_arguments)]
fn trace(
    mut context: RenderContext,
    view: ViewQuery<
        (
            &DirectSunSegments,
            &ExtractedView,
            &ViewUniformOffset,
            &ViewPrepassTextures,
            &Msaa,
            Option<&MainPassResolutionOverride>,
        ),
        With<DepthPrepass>,
    >,
    frame: Res<FrameOwner>,
    scenes: Res<Scenes>,
    published: Res<Published>,
    settings: Res<Settings>,
    uniforms: Res<ViewUniforms>,
    lights: Query<(&MainEntity, &ExtractedDirectionalLight)>,
    device: Res<RenderDevice>,
    pipeline: Option<Res<TracePipeline>>,
    cost: Option<ResMut<cost::Frame>>,
) {
    let (output, view, offset, prepass, msaa, override_size) = view.into_inner();
    let (Some(selection), Some(scene), Some(pipeline), Some(depth), Some(view_buffer)) = (
        frame.0.as_ref(),
        scenes.ready(&published, &frame),
        pipeline,
        prepass.depth_only_view(),
        uniforms.uniforms.buffer(),
    ) else {
        return;
    };
    // The first receiver class has a single extracted directional light. This
    // is deliberately conservative when other rooms/layers have other suns.
    let Ok((light_id, light)) = lights.single() else {
        return;
    };
    if light_id.id() != selection.sun
        || !light.shadow_maps_enabled
        || light.soft_shadow_size.is_some_and(|s| s != 0.)
        || selection.eye != view.retained_view_entity.main_entity.id()
        || view.clip_from_world.is_some()
        || *msaa != Msaa::Off
        || override_size.is_some_and(|s| s.0 != view.viewport.zw())
    {
        return;
    }
    let sun = -Vec3::from_array(scene.sun.direction).normalize();
    if !sun.abs_diff_eq(*light.transform.back(), 1e-5) {
        return;
    }
    let viewport = view.viewport;
    let size = UVec2::from_array(settings.region_pixels).min(viewport.zw());
    if !settings.admits(size, scene.unknown_count)
        || size.min_element() == 0
        || viewport.x as u64 + viewport.z as u64 > prepass.size.width as u64
        || viewport.y as u64 + viewport.w as u64 > prepass.size.height as u64
    {
        return;
    }
    let origin = viewport.xy() + (viewport.zw() - size) / 2;
    let mut params = Vec::with_capacity(128);
    for n in viewport
        .to_array()
        .into_iter()
        .chain([origin.x, origin.y, size.x, size.y])
    {
        params.extend_from_slice(&n.to_le_bytes());
    }
    for xyz in [
        sun.to_array(),
        scene.domain.min,
        scene.domain.max,
        scene.world.min,
        scene.world.max,
    ] {
        for v in xyz.into_iter().chain([0.]) {
            params.extend_from_slice(&v.to_le_bytes());
        }
    }
    params.extend_from_slice(&scene.unknown_count.to_le_bytes());
    params.resize(128, 0);
    let raw = device.wgpu_device();
    let params = raw.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("opaque sun segment parameters"),
        contents: &params,
        usage: BufferUsages::UNIFORM,
    });
    let resources = [
        scene.tlas.as_binding(),
        scene.surfaces.as_entire_binding(),
        scene.normals.as_entire_binding(),
        scene.unknown.as_entire_binding(),
        wgpu::BindingResource::TextureView(depth),
        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer: view_buffer,
            offset: u64::from(offset.offset),
            size: std::num::NonZeroU64::new(192),
        }),
        params.as_entire_binding(),
        output.0.as_entire_binding(),
    ];
    let entries = resources
        .into_iter()
        .enumerate()
        .map(|(id, resource)| wgpu::BindGroupEntry {
            binding: id as u32,
            resource,
        })
        .collect::<Vec<_>>();
    let bindings = raw.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("current direct sun scene and receiving eye"),
        layout: &pipeline.0.get_bind_group_layout(0),
        entries: &entries,
    });
    if let Some(mut frame) = cost {
        frame.issued = Some((scene.generation, params.size(), size.to_array()));
    }
    let recorder = context.diagnostic_recorder();
    let encoder = context.command_encoder();
    let diagnostics = recorder.as_deref();
    let span = diagnostics
        .map(|recorder| recorder.job_time_span(encoder, "rt_sun_segments", scene.generation));
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("rt_sun_segments"),
            ..Default::default()
        });
        pass.set_pipeline(&pipeline.0);
        pass.set_bind_group(0, &bindings, &[]);
        pass.dispatch_workgroups(size.x.div_ceil(8), size.y.div_ceil(8), 1);
    }
    if let Some(span) = span {
        span.end(encoder);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::RayPageSet;
    use std::num::NonZeroU32;

    #[test]
    fn segment_publication_checks_extracted_eye_room_sun_gpu_completion_and_live_pages() {
        let eye = Entity::from_bits(10);
        let sun_entity = Entity::from_bits(11);
        let sun = Sun {
            direction: [0., -1., 0.],
            color: [1.; 3],
            illuminance: 50000.,
            shadows: true,
            shadow_distance: 20.,
        };
        let pages = RayPageSet::default();
        let owner = Owner {
            mounted_skin_root: None,
            skin_pose: None,
            spot: None,
            draws: Some(pages.clone()),
            albedo: None,
            uncertain_caster: None,
            exterior_revision: 12,
            space: "room".into(),
            revision: 2,
            crossing: 1,
            layers: Default::default(),
            eye,
        };
        let mut frame = FrameOwner(
            Some(Selection {
                generation: 8,
                pages: pages.clone(),
                space: "room".into(),
                revision: 2,
                crossing: 1,
                eye,
                sun: sun_entity,
                authored: sun,
            }),
            Some(eye),
        );
        let mut publication = Published::default();
        publication.expected = Some(8);
        let completed = AtomicBool::default();
        assert!(owns(&owner, &publication, 8));
        assert!(!frame.accepts(&owner, 8, sun, &completed));
        completed.store(true, Ordering::Release);
        assert!(frame.accepts(&owner, 8, sun, &completed));
        assert!(!frame.accepts(&owner, 7, sun, &completed));
        let new_pages = Owner {
            draws: Some(RayPageSet::default()),
            ..owner.clone()
        };
        assert!(!frame.accepts(&new_pages, 8, sun, &completed));
        assert!(!frame.accepts(
            &owner,
            8,
            Sun {
                shadow_distance: 21.,
                ..sun
            },
            &completed
        ));
        frame.0.as_mut().unwrap().crossing += 1;
        assert!(!frame.accepts(&owner, 8, sun, &completed));
        frame.0.as_mut().unwrap().crossing -= 1;
        frame.1 = Some(sun_entity);
        assert!(!frame.accepts(&owner, 8, sun, &completed));
        publication.expected = Some(9);
        assert!(!owns(&owner, &publication, 8));
        publication.expected = Some(8);
        publication.reject(8);
        assert!(!owns(&owner, &publication, 8));
        publication.expected = Some(9);
        assert!(owns(&owner, &publication, 9));
        pages.invalidate();
        assert!(!owns(&owner, &publication, 9));
    }

    #[test]
    fn segment_admission_charges_native_pixels_unknown_volumes_and_aligned_storage() {
        let s = Settings {
            region_pixels: [96, 16],
            output_bytes: 8192,
            audit_budget_us: NonZeroU32::new(80).unwrap(),
            gpu_budget_us: NonZeroU32::new(350).unwrap(),
            estimated_ns_per_ray: NonZeroU32::new(150).unwrap(),
            estimated_ns_per_unknown_box: NonZeroU32::new(15).unwrap(),
        };
        assert_eq!(s.bytes(), Some(6176));
        assert!(s.admits(UVec2::new(96, 16), 5));
        assert!(!s.admits(UVec2::new(96, 16), 6));
        assert_eq!(
            Settings {
                region_pixels: [1, 1],
                ..s
            }
            .bytes(),
            Some(48)
        );
        assert_eq!(
            Settings {
                output_bytes: 6175,
                ..s
            }
            .bytes(),
            None
        );
        assert_eq!(
            Settings {
                region_pixels: [u32::MAX; 2],
                ..s
            }
            .bytes(),
            None
        );
        assert!(!s.admits(UVec2::splat(u32::MAX), u32::MAX));
    }
}
