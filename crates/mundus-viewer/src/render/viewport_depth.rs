//! One asynchronous opaque-depth sample from the main camera after its main pass.
mod hdr;
pub(crate) use hdr::DeferredProbeReadback;
mod phases;
mod terrain;
use super::MainEye;
use crate::config::lighting::RasterShadowFilter;
use bevy::{
    camera::{Camera, MainPassResolutionOverride},
    core_pipeline::{Core3d, Core3dSystems, prepass::ViewPrepassTextures},
    diagnostic::FrameCount,
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, RenderApp,
        camera::TemporalJitter,
        renderer::{RenderContext, RenderQueue, ViewQuery},
        view::{ExtractedView, RetainedViewEntity, ViewDepthStencilTexture, ViewTarget},
    },
};
use hdr::HdrInputs;
pub(crate) use phases::HdrPhases;
use std::sync::{Arc, OnceLock};
pub(crate) use terrain::{
    BATCH as TERRAIN_STROKE_BATCH, ReadbackError as TerrainStrokeReadbackError, TerrainStrokeDepth,
};

#[derive(Clone, Copy)]
struct Request {
    id: u64,
    camera: Entity,
    location: Location,
}

#[derive(Clone, Copy)]
enum Location {
    Physical(UVec2),
    Placement(UVec2),
    Navigation(UVec2),
    Viewport {
        uv: Vec2,
        hdr_control: Option<UVec2>,
        after_generation: Option<u64>,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct DepthResult {
    pub id: u64,
    /// Frame encoded by this readback. Set only by the on-submit callback.
    pub submitted_render_frame: Option<u32>,
    /// Receiver pipeline key captured with the submitted depth sample.
    pub raster_shadow_filter: Option<RasterShadowFilter>,
    pub depth: Option<f32>,
    /// Source depth and raw tag before rejecting an occluded placement sample.
    pub placement_prepass_depth: Option<f32>,
    pub raw_placement_tag: Option<u32>,
    /// Canonical authored row tag from the opaque or masked fragment at this pixel.
    pub placement_tag: Option<u32>,
    /// Reconstructed from the projection, jitter and pose of the sampled frame.
    pub world: Option<Vec3>,
}

fn receiver_depth(main: Option<f32>, geometry: Option<f32>) -> Option<f32> {
    main.filter(|&z| z > 0. && geometry == Some(z))
}

#[derive(Default)]
struct Readback {
    latest: Option<Request>,
    result: Option<DepthResult>,
}

#[derive(Resource, Default)]
pub(crate) struct ViewportDepth {
    sequence: u64,
    diagnostic: Readback,
    placement: Readback,
    navigation: Readback,
}

impl ViewportDepth {
    pub(crate) fn submit(&mut self, camera: Entity, pixel: UVec2) -> u64 {
        self.request(camera, Location::Physical(pixel))
    }

    pub(crate) fn submit_placement(&mut self, camera: Entity, pixel: UVec2) -> u64 {
        self.request(camera, Location::Placement(pixel))
    }

    pub(crate) fn submit_navigation(&mut self, camera: Entity, pixel: UVec2) -> u64 {
        self.request(camera, Location::Navigation(pixel))
    }

    pub(crate) fn clear_navigation(&mut self) {
        self.navigation = Readback::default();
    }

    pub(crate) fn take_navigation_result(&mut self) -> Option<DepthResult> {
        self.navigation.result.take()
    }

    /// Project two authored world points into the same main-eye depth/HDR request.
    pub(crate) fn submit_world_pair(
        &mut self,
        eye: Entity,
        camera: &Camera,
        pose: &GlobalTransform,
        points: [[f32; 3]; 2],
    ) -> Result<u64, &'static str> {
        let rect = camera
            .physical_viewport_rect()
            .ok_or("no physical viewport")?;
        let project = |world| {
            let ndc = camera.world_to_ndc(pose, Vec3::from_array(world))?;
            let uv = Vec2::new(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
            (uv.cmpge(Vec2::ZERO).all()
                && uv.cmplt(Vec2::ONE).all()
                && (0.0..=1.0).contains(&ndc.z))
            .then_some(uv)
        };
        let receiver = project(points[0]).ok_or("HDR receiver outside the viewport")?;
        let control = project(points[1]).ok_or("HDR control outside the viewport")?;
        let control = rect.min + (control * rect.size().as_vec2()).as_uvec2();
        Ok(self.submit_viewport(eye, receiver, Some(control), None))
    }

    pub(crate) fn submit_viewport(
        &mut self,
        camera: Entity,
        uv: Vec2,
        hdr_control: Option<UVec2>,
        after_generation: Option<u64>,
    ) -> u64 {
        self.request(
            camera,
            Location::Viewport {
                uv,
                hdr_control,
                after_generation,
            },
        )
    }

    fn request(&mut self, camera: Entity, location: Location) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        let id = self.sequence;
        let lane = match location {
            Location::Placement(_) => &mut self.placement,
            Location::Navigation(_) => &mut self.navigation,
            _ => &mut self.diagnostic,
        };
        lane.latest = Some(Request {
            id,
            camera,
            location,
        });
        lane.result = None;
        id
    }

    pub(crate) fn clear(&mut self) {
        self.diagnostic = Readback::default();
    }

    pub(crate) fn clear_placement(&mut self) {
        self.placement = Readback::default();
    }

    pub(crate) fn take_result(&mut self) -> Option<DepthResult> {
        self.diagnostic.result.take()
    }

    pub(crate) fn take_placement_result(&mut self) -> Option<DepthResult> {
        self.placement.result.take()
    }

    fn finish(&mut self, result: DepthResult) {
        let Some(lane) = [
            &mut self.placement,
            &mut self.navigation,
            &mut self.diagnostic,
        ]
        .into_iter()
        .find(|lane| lane.latest.is_some_and(|request| request.id == result.id)) else {
            return;
        };
        lane.latest = None;
        lane.result = Some(result);
    }
}

#[derive(Resource, Default)]
struct RenderRequests {
    // Remains here until the matching view actually encodes its sample this frame.
    pending: Option<Request>,
    in_flight: Option<Arc<OnceLock<DepthResult>>>,
    unavailable: Option<&'static str>,
    defer_for_phase: bool,
}

#[derive(Resource, Default)]
pub(super) struct PlacementPicking;

pub(crate) fn install_placement(app: &mut App) {
    app.init_resource::<PlacementPicking>();
    bevy::pbr::install_static_mesh_row_tags(app);
    install(app);
    terrain::install(app);
}

pub(crate) fn install(app: &mut App) {
    if app
        .sub_app(RenderApp)
        .world()
        .contains_resource::<RenderRequests>()
    {
        return;
    }
    app.init_resource::<ViewportDepth>();
    app.sub_app_mut(RenderApp)
        .init_resource::<RenderRequests>()
        .add_systems(ExtractSchedule, exchange)
        .add_systems(
            Core3d,
            sample
                .after(Core3dSystems::MainPass)
                .before(Core3dSystems::EarlyPostProcess),
        );
}

fn exchange(mut main: ResMut<MainWorld>, mut requests: ResMut<RenderRequests>) {
    // A duplicate phase deliberately held this one receiver request. Keep it
    // across render frames only while main still owns exactly the same request.
    if std::mem::take(&mut requests.defer_for_phase) {
        let depth = main.resource::<ViewportDepth>();
        let latest = depth.diagnostic.latest.map(|r| r.id);
        if depth.placement.latest.is_none()
            && depth.navigation.latest.is_none()
            && latest.is_some()
            && requests.pending.map(|r| r.id) == latest
        {
            return;
        }
        requests.pending = None;
    }
    // A missing camera, skipped render pass or unusable attachment must complete the click.
    if let Some(missed) = requests.pending.take() {
        let unavailable = requests.unavailable.take();
        if matches!(missed.location, Location::Placement(_)) {
            debug!(
                request_id = missed.id,
                reason = unavailable.unwrap_or("main_view_not_rendered"),
                "viewport placement unavailable"
            );
        }
        if matches!(
            missed.location,
            Location::Viewport {
                hdr_control: Some(_),
                ..
            }
        ) {
            warn!(
                "viewport_hdr id={} unavailable={}",
                missed.id,
                unavailable.unwrap_or("main_view_not_rendered")
            );
        }
        main.resource_mut::<ViewportDepth>().finish(DepthResult {
            id: missed.id,
            submitted_render_frame: None,
            raster_shadow_filter: None,
            placement_tag: None,
            depth: None,
            placement_prepass_depth: None,
            raw_placement_tag: None,
            world: None,
        });
    }
    if let Some(slot) = &requests.in_flight {
        let Some(result) = slot.get().copied() else {
            return;
        };
        requests.in_flight = None;
        main.resource_mut::<ViewportDepth>().finish(result);
    }
    let depth = main.resource::<ViewportDepth>();
    if let Some(request) = depth
        .placement
        .latest
        .or(depth.navigation.latest)
        .or(depth.diagnostic.latest)
    {
        if main.get::<MainEye>(request.camera).is_some() {
            requests.pending = Some(request);
        } else {
            main.resource_mut::<ViewportDepth>().finish(DepthResult {
                id: request.id,
                submitted_render_frame: None,
                raster_shadow_filter: None,
                placement_tag: None,
                depth: None,
                placement_prepass_depth: None,
                raw_placement_tag: None,
                world: None,
            });
        }
    }
}

const SHADER: &str = "
struct Sample { pixel: vec2<u32>, depth: f32, source_depth: f32, placement: u32 }
@group(0) @binding(0) var scene_depth: texture_depth_2d;
@group(0) @binding(1) var<storage, read_write> sample_data: Sample;
@group(0) @binding(2) var source_depth: texture_depth_2d;
@group(0) @binding(3) var placement_ids: texture_2d<u32>;
@compute @workgroup_size(1)
fn main() {
    sample_data.depth = textureLoad(scene_depth, vec2<i32>(sample_data.pixel), 0);
}
@compute @workgroup_size(1)
fn receiver() {
    sample_data.depth = textureLoad(scene_depth, vec2<i32>(sample_data.pixel), 0);
    sample_data.source_depth = textureLoad(source_depth, vec2<i32>(sample_data.pixel), 0);
}
@compute @workgroup_size(1)
fn placement() {
    let pixel = vec2<i32>(sample_data.pixel);
    sample_data.depth = textureLoad(scene_depth, pixel, 0);
    sample_data.source_depth = textureLoad(source_depth, pixel, 0);
    sample_data.placement = textureLoad(placement_ids, pixel, 0).x;
}
";

struct DepthSampler {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    sample: wgpu::Buffer,
    readback: wgpu::Buffer,
}

#[derive(Clone, Copy)]
enum SampleKind {
    Editor,
    Placement,
    Receiver,
    Hdr,
    DeferredHdr,
}

impl DepthSampler {
    fn new(device: &wgpu::Device, kind: SampleKind) -> Self {
        let (shader, entry, input, output) = match kind {
            SampleKind::Editor => (SHADER, "main", 8, 4),
            SampleKind::Placement => (SHADER, "placement", 8, 12),
            SampleKind::Receiver => (SHADER, "receiver", 8, 8),
            SampleKind::DeferredHdr => (
                hdr::PROBE_SHADER,
                "receiver",
                hdr::PROBE_INPUT_BYTES,
                (2 * hdr::PROBE_PIXEL_BYTES) as u64,
            ),
            SampleKind::Hdr => (hdr::SHADER, "receiver", hdr::INPUT_BYTES, hdr::OUTPUT_BYTES),
        };
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("editor viewport depth"),
            source: wgpu::ShaderSource::Wgsl(shader.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("editor viewport depth"),
            layout: None,
            module: &module,
            entry_point: Some(entry),
            compilation_options: default(),
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        let sample = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("editor depth sample"),
            // WGSL rounds Sample to its vec2 alignment.
            size: (input + output).max(24),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("editor depth readback"),
            size: output,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            pipeline,
            layout,
            sample,
            readback,
        }
    }
}

type SampleView = (
    Entity,
    &'static ExtractedView,
    &'static ViewDepthStencilTexture,
    &'static ViewTarget,
    Option<&'static TemporalJitter>,
    Option<&'static MainPassResolutionOverride>,
    Option<&'static ViewPrepassTextures>,
);

fn sample(
    view: ViewQuery<SampleView>,
    hdr_inputs: HdrInputs,
    mut requests: ResMut<RenderRequests>,
    mut samplers: Local<[Option<DepthSampler>; 5]>,
    queue: Res<RenderQueue>,
    frame: Res<FrameCount>,
    mut context: RenderContext,
) {
    let Some(request) = requests.pending else {
        return;
    };
    let (view_entity, view, depth, target, jitter, resolution, prepass) = view.into_inner();
    if view.retained_view_entity != RetainedViewEntity::new(request.camera.into(), None, 0) {
        return;
    }
    let texture = depth.texture();
    let viewport_min = view.viewport.xy();
    let size = resolution.map_or(view.viewport.zw(), |r| r.0);
    if size.min_element() == 0 {
        requests.unavailable = Some("empty_viewport");
        return;
    }
    let pixel = match request.location {
        Location::Physical(pixel) => pixel,
        Location::Placement(pixel) | Location::Navigation(pixel) => {
            let Some(pixel) = placement_pixel(pixel, viewport_min, view.viewport.zw(), size) else {
                return;
            };
            pixel
        }
        Location::Viewport { uv, .. } => viewport_min + (uv * size.as_vec2()).as_uvec2(),
    };
    if texture.format() != wgpu::TextureFormat::Depth32Float
        || texture.sample_count() != 1
        || !texture
            .usage()
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        || pixel.x >= texture.width()
        || pixel.y >= texture.height()
        || !pixel.cmpge(viewport_min).all()
        || !(pixel - viewport_min).cmplt(size).all()
    {
        requests.unavailable = Some("main_depth_format_usage_samples_or_extent");
        return;
    }
    let Some(depth_view) = depth.attachment.depth_stencil_views().depth_only_view() else {
        requests.unavailable = Some("main_depth_view");
        return;
    };
    let receiver = matches!(
        request.location,
        Location::Viewport { .. } | Location::Navigation(_)
    );
    let picking = matches!(request.location, Location::Placement(_));
    let source_view = if receiver || picking {
        // A portal draws source-plane frag_depth and destination-room color only in
        // the main pass. The copied prepass preserves the actual source geometry.
        let Some(source) = prepass
            .filter(|p| p.size == texture.size())
            .and_then(|p| p.depth_only_view())
        else {
            requests.unavailable = Some("prepass_depth_format_usage_samples_or_extent");
            return;
        };
        Some(source)
    } else {
        None
    };
    let placement_ids = if picking {
        let Some(ids) = prepass.and_then(ViewPrepassTextures::placement_id_view) else {
            requests.unavailable = Some("placement_ids");
            return;
        };
        Some(ids)
    } else {
        None
    };
    let hdr = match request.location {
        Location::Viewport {
            hdr_control: Some(control),
            ..
        } => {
            // The ordinary receiver only needs the depth view. Inspect the
            // actual prepass texture before binding it in the HDR diagnostic.
            let source = prepass
                .and_then(|p| p.depth.as_ref())
                .map(|p| &p.texture.texture);
            if !source.is_some_and(|t| {
                t.format() == wgpu::TextureFormat::Depth32Float
                    && t.size() == texture.size()
                    && t.sample_count() == 1
                    && t.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)
            }) {
                requests.unavailable = Some("prepass_depth_format_usage_samples_or_extent");
                return;
            }
            match hdr_inputs.capture(
                request.camera,
                view_entity,
                view,
                depth,
                target,
                size,
                pixel,
                control,
                jitter,
                prepass,
            ) {
                Ok(hdr) => Some(hdr),
                Err(reason) => {
                    warn!("viewport_hdr id={} unavailable={reason}", request.id);
                    None
                }
            }
        }
        _ => None,
    };
    let waiting = matches!(request.location, Location::Viewport { after_generation: Some(previous), .. }
        if !hdr.as_ref().is_some_and(|h| h.current_after(previous)));
    if waiting || hdr.as_ref().is_some_and(hdr::HdrCapture::defer_duplicate) {
        requests.defer_for_phase = true;
        return;
    }
    let device = context.render_device().wgpu_device();
    let probe = hdr.as_ref().and_then(|h| h.bindings.as_ref());
    let kind = if probe.is_some() {
        SampleKind::DeferredHdr
    } else if hdr.is_some() {
        SampleKind::Hdr
    } else if picking {
        SampleKind::Placement
    } else if receiver {
        SampleKind::Receiver
    } else {
        SampleKind::Editor
    };
    let sampler = samplers[kind as usize].get_or_insert_with(|| DepthSampler::new(device, kind));
    let entries = [
        wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(depth_view),
        },
        wgpu::BindGroupEntry {
            binding: 1,
            resource: sampler.sample.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 2,
            resource: wgpu::BindingResource::TextureView(source_view.unwrap_or(depth_view)),
        },
    ];
    let hdr_entries;
    let entries = if hdr.is_some() || picking {
        let [scene, buffer, source] = entries;
        hdr_entries = [
            scene,
            buffer,
            source,
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(
                    placement_ids.unwrap_or_else(|| target.main_texture_view()),
                ),
            },
        ];
        &hdr_entries[..]
    } else {
        &entries[..if receiver { 3 } else { 2 }]
    };
    let probe_entries;
    let entries = if let Some(p) = probe {
        let mut extended = entries.to_vec();
        for (binding, resource) in [
            (4, wgpu::BindingResource::TextureView(&p.gbuffer)),
            (5, wgpu::BindingResource::TextureView(&p.pass_id)),
            (6, wgpu::BindingResource::TextureView(&p.atlas)),
            (7, wgpu::BindingResource::Sampler(&p.sampler)),
            (8, p.uniform_binding()),
        ] {
            extended.push(wgpu::BindGroupEntry { binding, resource });
        }
        probe_entries = extended;
        &probe_entries[..]
    } else {
        entries
    };
    let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("editor depth sample bindings"),
        layout: &sampler.layout,
        entries,
    });
    let mut coordinates = [0; 8];
    coordinates[..4].copy_from_slice(&pixel.x.to_le_bytes());
    coordinates[4..].copy_from_slice(&pixel.y.to_le_bytes());
    queue.write_buffer(&sampler.sample, 0, &coordinates);
    if let Some(hdr) = &hdr {
        queue.write_buffer(&sampler.sample, 8, &hdr.control_bytes());
    }
    let mut projection = view.clip_from_view;
    if let Some(jitter) = jitter {
        jitter.jitter_projection(&mut projection, size.as_vec2());
    }
    let world_from_clip = view.world_from_view.to_matrix() * projection.inverse();
    if let Some(hdr) = &hdr
        && hdr.bindings.is_some()
    {
        queue.write_buffer(&sampler.sample, 16, &hdr.probe_input(world_from_clip));
    }
    let encoder = context.command_encoder();
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("editor viewport depth"),
            ..default()
        });
        pass.set_pipeline(&sampler.pipeline);
        pass.set_bind_group(0, &bindings, &[]);
        pass.dispatch_workgroups(if hdr.is_some() { 2 } else { 1 }, 1, 1);
    }
    encoder.copy_buffer_to_buffer(
        &sampler.sample,
        match kind {
            SampleKind::DeferredHdr => hdr::PROBE_INPUT_BYTES,
            SampleKind::Hdr => hdr::INPUT_BYTES,
            _ => 8,
        },
        &sampler.readback,
        0,
        sampler.readback.size(),
    );
    let slot = Arc::new(OnceLock::new());
    requests.in_flight = Some(slot.clone());
    requests.pending = None;
    debug!(
        "editor viewport depth encoded id={} pixel={},{}",
        request.id, pixel.x, pixel.y
    );
    let readback = sampler.readback.clone();
    let render_frame = frame.0;
    let raster_shadow_filter = hdr_inputs.raster_shadow_filter(view.retained_view_entity);
    encoder.map_buffer_on_submit(&sampler.readback, wgpu::MapMode::Read, .., move |mapped| {
        let mut tag = None;
        let depths = mapped.ok().and_then(|()| {
            let value = readback
                .slice(..)
                .get_mapped_range()
                .ok()
                .and_then(|bytes| {
                    if let Some(capture) = &hdr {
                        return capture.report(request.id, &bytes, world_from_clip);
                    }
                    if picking {
                        tag = Some(u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?));
                    }
                    let read = |offset| {
                        let z = f32::from_le_bytes(bytes.get(offset..offset+4)?.try_into().ok()?);
                        (0.0..=1.0).contains(&z).then_some(z)
                    };
                    Some((read(0)?, read(4)))
                });
            readback.unmap();
            value
        });
        if hdr.is_some() && depths.is_none() {
            warn!("viewport_hdr id={} unavailable=readback_or_invalid_depth", request.id);
        }
        let depth = depths.map(|(z, _)| z);
        let accepted = if receiver || picking {
            let source = depths.and_then(|(_, z)| z);
            let accepted = receiver_depth(depth, source);
            if picking {
                debug!(
                    request_id = request.id, render_frame, pixel_x = pixel.x, pixel_y = pixel.y,
                    main_depth = ?depth, prepass_depth = ?source, raw_tag = ?tag,
                    "viewport placement sampled"
                );
            } else {
                debug!("viewport receiver depth id={} pixel={},{} main={depth:?} prepass={source:?} accepted={accepted:?}",
                    request.id, pixel.x, pixel.y);
            }
            accepted
        } else {
            debug!("editor viewport depth completed id={} pixel={},{} depth={depth:?}", request.id, pixel.x, pixel.y);
            depth
        };
        let _ = slot.set(DepthResult {
            id: request.id,
            submitted_render_frame: depth.map(|_| render_frame),
            raster_shadow_filter: depth.and(raster_shadow_filter),
            depth,
            placement_prepass_depth: if picking { depths.and_then(|(_, z)| z) } else { None },
            raw_placement_tag: tag,
            placement_tag: accepted.and(tag).filter(|&id| id != 0),
            world: accepted.and_then(|z| opaque_world(world_from_clip, viewport_min, size, pixel, z)),
        });
    });
}

/// Map the displayed pixel center to the matching texel when the main pass uses
/// a different internal resolution. Preserve the integer coordinates at native size.
fn placement_pixel(pixel: UVec2, origin: UVec2, viewport: UVec2, rendered: UVec2) -> Option<UVec2> {
    if !pixel.cmpge(origin).all()
        || !(pixel - origin).cmplt(viewport).all()
        || rendered.min_element() == 0
    {
        return None;
    }
    let p = pixel - origin;
    let texel =
        |p: u32, v: u32, r: u32| ((f64::from(p) + 0.5) * f64::from(r) / f64::from(v)) as u32;
    Some(
        origin
            + UVec2::new(
                texel(p.x, viewport.x, rendered.x),
                texel(p.y, viewport.y, rendered.y),
            ),
    )
}

fn opaque_world(
    world_from_clip: Mat4,
    viewport_min: UVec2,
    size: UVec2,
    pixel: UVec2,
    z: f32,
) -> Option<Vec3> {
    let ndc =
        (((pixel - viewport_min).as_vec2() + 0.5) / size.as_vec2() * 2. - 1.) * Vec2::new(1., -1.);
    let p = world_from_clip.project_point3(ndc.extend(z));
    (z > 0. && p.is_finite()).then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn composited_aperture_rejects_hidden_geometry_and_keeps_nearer_opaque_depth() {
        // Reverse-Z main contains the aperture; prepass contains the source wall.
        assert_eq!(receiver_depth(Some(0.8), Some(0.1)), None);
        assert_eq!(receiver_depth(Some(1.), Some(0.1)), None); // aperture inside near plane
        assert_eq!(receiver_depth(Some(0.9), Some(0.9)), Some(0.9)); // foreground in both
        assert_eq!(receiver_depth(Some(0.9), None), None);
        assert_eq!(receiver_depth(Some(0.), Some(0.)), None);
        assert!(!crate::render::Aperture::enable_prepass());
    }

    #[test]
    fn cancelled_and_superseded_depth_results_cannot_replace_the_latest_click() {
        let mut depth = ViewportDepth::default();
        let submit = |depth: &mut ViewportDepth| depth.submit(Entity::PLACEHOLDER, UVec2::ZERO);
        let first = submit(&mut depth);
        let second = submit(&mut depth);
        depth.finish(DepthResult {
            id: first,
            submitted_render_frame: Some(10),
            placement_prepass_depth: Some(0.5),
            raw_placement_tag: Some(1),
            placement_tag: Some(1),
            raster_shadow_filter: None,
            depth: Some(0.5),
            world: None,
        });
        assert!(depth.take_result().is_none());
        depth.clear();
        depth.finish(DepthResult {
            id: second,
            submitted_render_frame: Some(11),
            placement_prepass_depth: Some(0.5),
            raw_placement_tag: Some(2),
            placement_tag: Some(2),
            raster_shadow_filter: None,
            depth: Some(0.25),
            world: None,
        });
        assert!(depth.take_result().is_none());
        let last = submit(&mut depth);
        depth.finish(DepthResult {
            id: last,
            submitted_render_frame: None,
            placement_prepass_depth: None,
            raw_placement_tag: None,
            placement_tag: None,
            raster_shadow_filter: None,
            depth: None,
            world: None,
        });
        let unavailable = depth.take_result().unwrap();
        assert_eq!(unavailable.id, last);
        assert_eq!(unavailable.depth, None);
        assert!(depth.take_result().is_none());
    }

    #[test]
    fn diagnostic_depth_requests_leave_the_pending_placement_and_its_result_alone() {
        let mut depth = ViewportDepth::default();
        let placement = depth.submit_placement(Entity::PLACEHOLDER, UVec2::ZERO);
        depth.submit(Entity::PLACEHOLDER, UVec2::ONE);
        depth.clear();
        depth.finish(DepthResult {
            id: placement,
            submitted_render_frame: Some(11),
            placement_prepass_depth: Some(0.5),
            raw_placement_tag: Some(2),
            placement_tag: Some(2),
            raster_shadow_filter: None,
            depth: Some(0.5),
            world: None,
        });
        assert!(depth.take_result().is_none());
        let chosen = depth.take_placement_result().unwrap();
        assert_eq!(chosen.id, placement);
        assert_eq!(chosen.placement_tag, Some(2));
    }

    #[test]
    fn placement_samples_the_displayed_pixel_center_at_main_pass_resolution() {
        let origin = UVec2::new(60, 30);
        let viewport = UVec2::new(100, 70);
        let last = origin + viewport - UVec2::ONE;
        assert_eq!(
            placement_pixel(last, origin, viewport, viewport),
            Some(last)
        );
        assert_eq!(
            placement_pixel(last, origin, viewport, viewport / 2),
            Some(UVec2::new(109, 64))
        );
        assert_eq!(
            placement_pixel(last + UVec2::X, origin, viewport, viewport),
            None
        );
        assert_eq!(
            placement_pixel(origin - UVec2::Y, origin, viewport, viewport),
            None
        );
    }
}
