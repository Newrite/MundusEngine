mod point_preview;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use bevy::{
    camera::{CompositingSpace, MainPassResolutionOverride},
    core_pipeline::{
        Core3d, Core3dSystems,
        prepass::{DeferredPrepass, PlacementIdPrepass, ViewPrepassTextures},
    },
    diagnostic::FrameCount,
    light::IrradianceVolume,
    pbr::{PlanarWaterReceiver, RenderViewLightProbes, ViewShadowBindings, prepare_mesh_view_bind_groups},
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, Render, RenderApp, RenderSystems,
        camera::{ExtractedCamera, TemporalJitter},
        diagnostic::RecordDiagnostics,
        render_asset::RenderAssets,
        render_resource::{PipelineCache, ShaderType, encase::UniformBuffer},
        renderer::{RenderContext, ViewQuery},
        texture::GpuImage,
        view::{
            ExtractedView, ResolvedCompositingSpace, RetainedViewEntity, ViewDepthStencilTexture,
            ViewTarget, ViewUniformOffset,
        },
    },
};
use bevy_egui::render::systems::{EguiTextureBindGroups, EguiTextureId};
use bevy_pbr::{
    AmbientOcclusionDiagnostic, ScreenSpaceAmbientOcclusionResources,
    deferred::{DeferredFrameDiagnostic, SkipDeferredLighting, deferred_lighting},
};
use wgpu::util::DeviceExt;

use super::{id_source::IdSource, *};
use crate::{config::lighting::AppliedAmbientOcclusion, render::lighting::EffectiveLighting};

pub(super) fn install(app: &mut App, timing: bool) {
    let terrain = bevy_wilderness::streamed::StreamedSurface::render_shader(app);
    let grass = bevy_grass::GrassPlugin::render_shaders(app);
    bevy_pbr::install_geometry_diagnostics(app, terrain, grass);
    if timing { super::geometry_timing::install(app); }
    app.sub_app_mut(RenderApp)
        .init_resource::<Exchange>()
        .init_resource::<geometry::Outputs>()
        .add_systems(ExtractSchedule, exchange)
        .add_systems(
            Render,
            prepare_deferred
                .in_set(RenderSystems::PrepareResources)
                .before(prepare_mesh_view_bind_groups)
                .run_if(has_request),
        )
        .add_systems(
            Core3d,
            geometry::raster
                .after(Core3dSystems::PostProcess)
                .after(deferred_lighting)
                .before(read_frame)
                .run_if(has_geometry_request),
        )
        .add_systems(
            Core3d,
            read_frame
                .after(Core3dSystems::PostProcess)
                .after(deferred_lighting)
                .after(crate::render::selection_outline::SelectionOutlinePass)
                .before(bevy_egui::render::egui_pass)
                .run_if(has_display_or_request),
        );
}

/// The installed headless proof keeps a non-prepass shader unresolved while
/// selecting and exporting the ordinary diagnostic view.
pub(crate) fn install_unrelated_shader_probe(app: &mut App) {
    use bevy::render::{RenderStartup, render_resource::ComputePipelineDescriptor};
    use bevy::shader::Shader;

    let unpopulated = app
        .world_mut()
        .resource_mut::<Assets<Shader>>()
        .reserve_handle();
    app.sub_app_mut(RenderApp).add_systems(
        RenderStartup,
        move |mut commands: Commands, cache: Res<PipelineCache>| {
            let pipeline = cache.queue_compute_pipeline(ComputePipelineDescriptor {
                label: Some("unrelated diagnostic test pipeline".into()),
                shader: unpopulated.clone(),
                ..default()
            });
            commands.insert_resource(UnrelatedShaderProbe(pipeline));
        },
    );
}

#[derive(Resource)]
struct UnrelatedShaderProbe(bevy::render::render_resource::CachedComputePipelineId);

#[derive(Resource, Default)]
pub(super) struct Exchange {
    pub request: Option<ExtractedRequest>,
    pub in_flight: Option<Readback>,
    active: Option<preview::Active>,
    presented: Vec<preview::Presented>,
}

#[derive(Clone, Copy)]
enum AoSource {
    Disabled,
    Unsupported(&'static str),
    Pending,
    Enabled,
}

pub(super) struct ExtractedRequest {
    pub request: Request,
    pub eye: Entity,
    pub selection: Option<geometry::Selection>,
    timing: bool,
    space: String,
    placement: Option<PlacementPickContext>,
    id_enabled: bool,
    implicit_id: bool,
    prepass_needed: bool,
    ao: AoSource,
    aperture: Option<Aperture>,
    world: Option<world::Inputs>,
}

#[derive(Clone, Copy, Debug)]
struct Aperture {
    entity: Entity,
    origin: Vec3,
    right_extent: Vec4,
    up_extent: Vec4,
}

type Mapping = Arc<Mutex<Option<Result<Vec<u32>, ()>>>>;

pub(super) struct Readback {
    pub frame: Frame,
    pub timing: Option<super::geometry_timing::Pending>,
    maps: Vec<(usize, Mapping)>,
    world: Option<world::Pending>,
}

fn has_request(exchange: Res<Exchange>) -> bool {
    exchange.request.as_ref().is_some_and(|request| request.request.id != 0)
}

fn has_display_or_request(exchange: Res<Exchange>) -> bool {
    exchange.request.is_some() || exchange.active.is_some()
}

fn has_geometry_request(exchange: Res<Exchange>) -> bool {
    exchange.request.as_ref().is_some_and(|request| {
        request.request.modes.iter().any(|mode| mode.terrain_surface() || mode.geometry().is_some())
    })
}

fn prepare_deferred(world: &mut World) {
    if let Some(request) = &world.resource::<Exchange>().request {
        let eye = request.eye;
        let layout = deferred::layout(&request.request.modes);
        let capture_irradiance = request.request.modes.contains(&Mode::GiCoverage);
        deferred::prepare(world, eye, layout, capture_irradiance);
    }
}

fn implicit_id(request: &Request) -> bool {
    !request.modes.contains(&Mode::Id)
        && request.modes.iter().any(|&mode| !mode.world() && !preview::selected_points(mode))
        && request.preview.as_ref().is_none_or(|preview| preview.pixel.is_some())
}

fn exchange(world: &mut World) {
    if let Some(mut overlays) = world.get_resource_mut::<overlay::Prepared>() {
        overlays.retire();
    }
    world.remove_resource::<bevy::render::render_phase::SubmittedGeometry>();
    if world.contains_resource::<DeferredFrameDiagnostic>() {
        world.remove_resource::<DeferredFrameDiagnostic>();
    }
    world.resource_scope(|world, mut main: Mut<MainWorld>| {
        let mut exchange = world.resource_mut::<Exchange>();
        exchange.request = None;
        let mut diagnostics = main.resource_mut::<Diagnostics>();
        exchange.active.clone_from(&diagnostics.active_preview);
        std::mem::swap(&mut diagnostics.presented_previews, &mut exchange.presented);
        exchange.presented.clear();
        let wanted = diagnostics.next_request().map(|request| request.id);
        if exchange.in_flight.as_ref().is_some_and(|readback| {
            Some(readback.frame.request) != wanted
        }) {
            debug!(request = ?exchange.in_flight.as_ref().map(|readback| readback.frame.request),
                ?wanted, "retired obsolete render diagnostic request");
            exchange.in_flight = None;
        }
        let available = exchange.in_flight.as_ref().is_some_and(|readback| {
            readback.maps.iter().all(|(_, map)| map.lock().expect("GPU callback does not unwind").is_some())
                && readback.world.as_ref().is_none_or(|world| world.ready())
                && readback.timing.as_ref().is_none_or(|timing| timing.ready())
        });
        if available && let Some(mut readback) = exchange.in_flight.take() {
            for (index, map) in readback.maps {
                let plane = &mut readback.frame.planes[index];
                let result = map.lock().expect("GPU callback does not unwind").take().and_then(Result::ok);
                if let Some(words) = result {
                    plane.words = words;
                    if readback.frame.preview.is_none() {
                        geometry::qualify_output(plane);
                    }
                } else {
                    plane.availability = Availability::new(Status::Failed, Some("GPU staging map failed"));
                    plane.source_frame = None;
                }
            }
            readback.frame.timing = readback.timing.map(|timing| timing.finish());
            if let Some(pending) = readback.world {
                let mut report = pending.finish();
                let backdrop = readback.frame.plane(Mode::Final).is_some_and(|plane| {
                    plane.availability.status == Status::Ready
                        && plane.source_frame == Some(readback.frame.frame)
                });
                let compare_main = backdrop && readback.frame.plane(Mode::MainLod).is_some();
                for plane in &mut readback.frame.planes {
                    if plane.mode.world() && !plane.mode.producer_image() {
                        plane.availability = report.availability(plane.mode);
                        plane.source_frame = report.source_frame(plane.mode);
                    }
                    if plane.mode == Mode::ShadowLod
                        && plane.availability.status == Status::Ready
                        && let Some(receipt) = plane.producer
                    {
                        report.prepare_shadow_groups(receipt, readback.frame.camera.entity);
                        report.prepare_shadow_witness(receipt, compare_main.then_some(&readback.frame.camera));
                    }
                    if plane.mode.spatial() {
                        if backdrop {
                            report.prepare_map(&readback.frame.camera, plane.mode);
                        } else {
                            plane.availability = Availability::pending("same-frame scene image unavailable");
                            plane.source_frame = None;
                        }
                    }
                }
                readback.frame.world = Some(report);
            }
            let mut diagnostics = main.resource_mut::<Diagnostics>();
            if Some(readback.frame.request) == wanted {
                debug!(request = readback.frame.request, render_frame = readback.frame.frame,
                    origin = ?readback.frame.camera.viewport_origin, size = ?readback.frame.camera.viewport_size,
                    "render diagnostic request completed");
                if readback.frame.preview.is_some() {
                    diagnostics.preview_frame = Some(readback.frame);
                    diagnostics.preview_request = None;
                } else {
                    diagnostics.latest = Some(readback.frame);
                    diagnostics.request = None;
                }
            }
        }
        let diagnostics = main.resource::<Diagnostics>();
        let request = exchange.in_flight.is_none().then(|| diagnostics.next_request()).flatten().cloned();
        let timing = diagnostics.launch.timing && request.as_ref().is_some_and(|request| request.preview.is_none());
        if request.is_some() || exchange.active.is_some() {
            let mut cameras = main.query_filtered::<(Entity, Has<PlacementIdPrepass>, Option<&EffectiveLighting>), With<MainEye>>();
            if let Ok((eye, id_enabled, effective)) = cameras.single(&main) {
                let space = main.resource::<crate::Pilot>().space.clone();
                let request = request.unwrap_or(Request { id: 0, modes: Vec::new(), shadow: None, preview: None });
                let implicit_id = id_enabled && implicit_id(&request);
                let requested_id = id_enabled && (implicit_id || request.modes.contains(&Mode::Id));
                let current_id = id_enabled && exchange.active.as_ref().is_some_and(|active| {
                    active.outputs.iter().any(|(mode, _)| *mode == Mode::Id)
                });
                let prepass_needed = requested_id || current_id || request.modes.iter().any(|mode| mode.deferred());
                let placement = requested_id.then(|| main.resource::<Stream>().placement_pick_context(&space, eye)).flatten();
                let ao = match effective.map(|light| light.applied.ambient_occlusion) {
                    None => AoSource::Pending,
                    Some(AppliedAmbientOcclusion::Disabled) => AoSource::Disabled,
                    Some(AppliedAmbientOcclusion::UnsupportedDevice) => AoSource::Unsupported("ambient occlusion is unavailable on this device"),
                    Some(AppliedAmbientOcclusion::Multisampled) => AoSource::Unsupported("the ambient occlusion producer requires a single-sampled camera"),
                    Some(AppliedAmbientOcclusion::Vbao(_)) => AoSource::Enabled,
                };
                let aperture = prepass_needed.then(|| main.get_resource::<crate::render::Surface>()).flatten().filter(|surface| {
                    surface.main_camera == eye && main.get::<Visibility>(surface.entity) == Some(&Visibility::Visible)
                }).and_then(|surface| {
                    let material = main.resource::<Assets<crate::render::Aperture>>().get(&surface.material)?;
                    Some(Aperture {
                        entity: surface.entity,
                        origin: material.origin_ready.truncate(),
                        right_extent: material.right_width,
                        up_extent: material.up_height,
                    })
                });
                let selection = request.modes.iter().any(|mode| mode.geometry().is_some_and(|mode| mode.selected()))
                    .then(|| {
                        let workspace = main.get_resource::<crate::editor::records::Workspace>();
                        let placement = workspace
                            .and_then(|workspace| workspace.geometry_placement(&space))
                            .map(GeometryPlacement::into_owned);
                        let outline = main.get_resource::<crate::render::selection_outline::SelectionOutline>()?;
                        let (draws, pending) = outline.geometry_selection(eye);
                        let pending = pending || workspace.is_some_and(|workspace| workspace.outline_lookup_pending());
                        if placement.is_none() && draws.is_empty() && !pending { return None; }
                        Some(geometry::Selection { placement, draws: draws.to_vec(), pending })
                    }).flatten();
                let world = world::Inputs::extract(&main, &request.modes, eye, &space);
                exchange.request = Some(ExtractedRequest { request, eye, space, placement, id_enabled, implicit_id, prepass_needed, ao, aperture, selection, timing, world });
            }
        }
        let ao_view = exchange.request.as_ref().filter(|request| {
            matches!(request.ao, AoSource::Enabled) && request.request.modes.contains(&Mode::Ao)
        }).map(|request| RetainedViewEntity::new(request.eye.into(), None, 0));
        if let Some(view) = ao_view {
            world.insert_resource(AmbientOcclusionDiagnostic { view, encoded_frame: None });
        } else if world.contains_resource::<AmbientOcclusionDiagnostic>() {
            world.remove_resource::<AmbientOcclusionDiagnostic>();
        }
    });
    if let Some(request) = world.resource::<Exchange>().request.as_ref()
        && let Some(inputs) = request.world.as_ref()
    {
        let geometry = inputs.observer(request.eye, &request.request.modes);
        world.insert_resource(geometry);
    }
}

type DiagnosticView = (
    &'static ExtractedView,
    &'static ExtractedCamera,
    &'static ViewTarget,
    Option<&'static ViewDepthStencilTexture>,
    Option<&'static ViewPrepassTextures>,
    Option<&'static ScreenSpaceAmbientOcclusionResources>,
    Option<&'static TemporalJitter>,
    Option<&'static MainPassResolutionOverride>,
    Option<&'static ResolvedCompositingSpace>,
    Has<DeferredPrepass>,
    Has<ViewUniformOffset>,
    Option<&'static RenderViewLightProbes<IrradianceVolume>>,
    Has<SkipDeferredLighting>,
    (Option<&'static ViewShadowBindings>, Option<&'static PlanarWaterReceiver>),
);

#[derive(Clone, Copy, ShaderType)]
struct Params {
    viewport: UVec4,
    extents: UVec4,
    clip_to_view: Mat4,
    world_from_view: Mat4,
    color_space: UVec4,
    world_from_clip: Mat4,
    eye: Vec4,
    aperture_origin: Vec4,
    aperture_right: Vec4,
    aperture_up: Vec4,
    probe: UVec4,
}

#[derive(Default)]
struct Pipelines {
    shader: Option<wgpu::ShaderModule>,
    modes: HashMap<Mode, wgpu::ComputePipeline>,
    direct: HashMap<Mode, wgpu::ComputePipeline>,
    points: Option<point_preview::Pipelines>,
    preview: Option<wgpu::ComputePipeline>,
    terrain: [Option<wgpu::ComputePipeline>; 2],
}

impl Pipelines {
    fn shader(
        shader: &mut Option<wgpu::ShaderModule>,
        device: &wgpu::Device,
    ) -> wgpu::ShaderModule {
        shader
            .get_or_insert_with(|| {
                device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("mundus render diagnostics"),
                    source: wgpu::ShaderSource::Wgsl(
                        concat!(include_str!("readback.wgsl"), include_str!("preview.wgsl"), include_str!("gpu/point_preview.wgsl")).into(),
                    ),
                })
            })
            .clone()
    }

    fn preview(&mut self, device: &wgpu::Device) -> &wgpu::ComputePipeline {
        let shader = Self::shader(&mut self.shader, device);
        self.preview.get_or_insert_with(|| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("render diagnostic display"),
                layout: None,
                module: &shader,
                entry_point: Some("display_preview"),
                compilation_options: default(),
                cache: None,
            })
        })
    }

    fn terrain(&mut self, device: &wgpu::Device, normal: bool) -> &wgpu::ComputePipeline {
        let shader = Self::shader(&mut self.shader, device);
        self.terrain[usize::from(normal)].get_or_insert_with(|| {
            let buffer = |binding, ty| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer { ty, has_dynamic_offset: false, min_binding_size: None },
                count: None,
            };
            let texture = |binding, sample_type| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            };
            let inputs = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("terrain diagnostic inputs"),
                entries: &[
                    buffer(0, wgpu::BufferBindingType::Uniform),
                    buffer(1, wgpu::BufferBindingType::Storage { read_only: false }),
                    texture(2, wgpu::TextureSampleType::Float { filterable: false }),
                    texture(3, wgpu::TextureSampleType::Depth),
                    buffer(7, wgpu::BufferBindingType::Uniform),
                ],
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("terrain diagnostic layout"),
                bind_group_layouts: &[Some(&inputs)],
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("render diagnostic terrain samples"),
                layout: Some(&layout),
                module: &shader,
                entry_point: Some(if normal { "terrain_geometric_normal" } else { "terrain_channel" }),
                compilation_options: default(),
                cache: None,
            })
        })
    }

    fn get(&mut self, device: &wgpu::Device, mode: Mode) -> &wgpu::ComputePipeline {
        self.pipeline(device, mode, false)
    }

    fn pipeline(&mut self, device: &wgpu::Device, mode: Mode, direct: bool) -> &wgpu::ComputePipeline {
        let shader = Self::shader(&mut self.shader, device);
        // The producer offset and arity are uniforms, so all of its channels
        // share the compute module entry point and the exact bind group layout.
        let mode = match mode {
            mode if mode.slot().is_some() => Mode::BaseColor,
            Mode::ScreenReflectionSource => Mode::ReflectionLod,
            _ => mode,
        };
        let pipelines = if direct { &mut self.direct } else { &mut self.modes };
        pipelines.entry(mode).or_insert_with(|| {
            let buffer = |binding, ty| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            };
            let texture = |binding, sample_type| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            };
            let mut entries = vec![buffer(0, wgpu::BufferBindingType::Uniform)];
            if direct {
                if mode != Mode::Id {
                    entries.push(buffer(9, wgpu::BufferBindingType::Uniform));
                }
                entries.push(wgpu::BindGroupLayoutEntry {
                    binding: 10,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                });
            } else {
                entries.push(buffer(1, wgpu::BufferBindingType::Storage { read_only: false }));
            }
            let depth = wgpu::TextureSampleType::Depth;
            let mut add_deferred_depth = || {
                entries.extend([
                    texture(3, depth),
                    texture(4, depth),
                    texture(5, wgpu::TextureSampleType::Uint),
                ]);
            };
            let name = match mode {
                mode if mode.geometry().is_some() => {
                    entries.push(texture(2, wgpu::TextureSampleType::Float { filterable: false }));
                    match mode {
                        Mode::VertexColor => {
                            entries.push(texture(8, wgpu::TextureSampleType::Float { filterable: false }));
                            "geometry_color"
                        }
                        Mode::Overdraw => "geometry_scalar",
                        Mode::Wireframe | Mode::TriangleDensity => "geometry_scalar_tag",
                        _ => "geometry_vector",
                    }
                }
                Mode::Final | Mode::Ao => {
                    entries.push(texture(
                        2,
                        wgpu::TextureSampleType::Float { filterable: false },
                    ));
                    if mode == Mode::Final {
                        "final_color"
                    } else {
                        entries.push(texture(3, depth));
                        "ambient_visibility"
                    }
                }
                Mode::Depth => {
                    entries.push(texture(3, depth));
                    "linear_depth"
                }
                Mode::ShadowLod => {
                    entries.push(texture(3, depth));
                    "caster_depth"
                }
                Mode::ReflectionLod | Mode::ScreenReflectionSource => {
                    entries.push(texture(2, wgpu::TextureSampleType::Float { filterable: false }));
                    "reflection_export"
                }
                Mode::Id => {
                    add_deferred_depth();
                    "instance_id"
                }
                Mode::GeometricNormal => {
                    add_deferred_depth();
                    "geometric_normal"
                }
                _ => {
                    add_deferred_depth();
                    entries.extend([
                        buffer(6, wgpu::BufferBindingType::Storage { read_only: true }),
                        buffer(7, wgpu::BufferBindingType::Uniform),
                    ]);
                    "deferred_channel"
                }
            };
            let name = if direct {
                match mode {
                    Mode::Final => "display_final",
                    Mode::Depth => "display_depth",
                    Mode::Id => "display_id",
                    _ => unreachable!("direct image uses an existing texture source"),
                }
            } else { name };
            let inputs = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("render diagnostic inputs"),
                entries: &entries,
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("render diagnostic layout"),
                bind_group_layouts: &[Some(&inputs)],
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("mundus render diagnostics"),
                layout: Some(&layout),
                module: &shader,
                entry_point: Some(name),
                compilation_options: default(),
                cache: None,
            })
        })
    }
}

struct Inputs<'a> {
    target: &'a ViewTarget,
    depth: Option<&'a ViewDepthStencilTexture>,
    prepass: Option<&'a ViewPrepassTextures>,
    ao: Option<&'a ScreenSpaceAmbientOcclusionResources>,
    ao_frame: Option<u32>,
    prepass_readiness: Result<(), Availability>,
    deferred: bool,
    skip_deferred: bool,
    diagnostic: Option<&'a DeferredFrameDiagnostic>,
    publication: Option<&'a crate::rtgi::Published>,
    probes: Option<&'a RenderViewLightProbes<IrradianceVolume>>,
    viewport: UVec4,
    main_size: UVec2,
}

struct Source<'a> {
    textures: Vec<(u32, &'a wgpu::TextureView)>,
    frame: u32,
    producer: Option<Producer<'a>>,
    gi: Option<deferred::GiReceipt>,
    terrain: Option<TerrainSource<'a>>,
}

struct TerrainSource<'a> {
    material: &'a wgpu::TextureView,
    depth: &'a wgpu::TextureView,
    marker_in_red: bool,
}

struct Producer<'a> {
    words: &'a wgpu::Buffer,
    stride: u32,
    offset: u32,
    requires_lit_material: bool,
}

impl<'a> Inputs<'a> {
    fn depth(&self) -> Result<&'a wgpu::TextureView, Availability> {
        let depth = self.depth.ok_or(Availability::pending(
            "main depth attachment is not prepared",
        ))?;
        let texture = depth.texture();
        let size = UVec2::new(texture.width(), texture.height());
        if texture.sample_count() != 1
            || !texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
            || !(self.viewport.xy() + self.main_size).cmple(size).all()
        {
            return Err(Availability::unsupported(
                "main depth attachment cannot be sampled at this viewport",
            ));
        }
        depth
            .attachment
            .depth_stencil_views()
            .depth_only_view()
            .map(std::ops::Deref::deref)
            .ok_or(Availability::unsupported(
                "main depth has no depth-only view",
            ))
    }

    fn deferred_depth(&self) -> Result<Vec<(u32, &'a wgpu::TextureView)>, Availability> {
        if !self.deferred || self.skip_deferred {
            return Err(Availability::unsupported(
                "selected camera does not run standard deferred PBR lighting",
            ));
        }
        let prepass = self.prepass.ok_or(Availability::pending(
            "deferred prepass attachments are not prepared",
        ))?;
        let ids = prepass
            .deferred_lighting_pass_id
            .as_ref()
            .ok_or(Availability::unsupported(
                "selected camera has no deferred lighting pass ID attachment",
            ))?;
        let depth = prepass.depth_only_view().ok_or(Availability::unsupported(
            "selected camera has no deferred source depth",
        ))?;
        let size = UVec2::new(prepass.size.width, prepass.size.height);
        if ids.texture.texture.sample_count() != 1
            || !ids
                .texture
                .texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
            || !(self.viewport.xy() + self.main_size).cmple(size).all()
        {
            return Err(Availability::unsupported(
                "deferred prepass is not sampleable at this viewport",
            ));
        }
        self.prepass_readiness?;
        Ok(vec![
            (3, self.depth()?),
            (4, depth),
            (5, &ids.texture.default_view),
        ])
    }

    fn source(
        &self,
        request: &ExtractedRequest,
        mode: Mode,
        frame: u32,
    ) -> Result<Source<'a>, Availability> {
        let mut source_frame = frame;
        let mut producer = None;
        let mut gi = None;
        let textures = match mode {
            Mode::Final => {
                let texture = self.target.main_texture();
                if texture.sample_count() != 1
                    || !texture
                        .usage()
                        .contains(wgpu::TextureUsages::TEXTURE_BINDING)
                {
                    return Err(Availability::unsupported(
                        "postprocessed color is not sampleable",
                    ));
                }
                vec![(2, &**self.target.main_texture_view())]
            }
            Mode::Depth => vec![(3, self.depth()?)],
            Mode::Id => {
                if !request.id_enabled {
                    return Err(Availability::unsupported(
                        "camera did not request the placement ID prepass",
                    ));
                }
                let prepass = self
                    .prepass
                    .ok_or(Availability::pending("camera prepass is not prepared"))?;
                let ids = prepass.placement_id_view().ok_or(Availability::unsupported(
                    "device or current prepass layout cannot provide the placement ID attachment",
                ))?;
                self.prepass_readiness?;
                let depth = prepass.depth_only_view().ok_or(Availability::unsupported(
                    "placement tags have no matching source depth attachment",
                ))?;
                let size = UVec2::new(prepass.size.width, prepass.size.height);
                if !(self.viewport.xy() + self.main_size).cmple(size).all() {
                    return Err(Availability::unsupported(
                        "placement prepass does not cover the main render extent",
                    ));
                }
                vec![(3, self.depth()?), (4, &**depth), (5, &**ids)]
            }
            Mode::Ao => {
                match request.ao {
                    AoSource::Disabled => {
                        return Err(Availability::new(
                            Status::Disabled,
                            Some("ambient occlusion is disabled"),
                        ));
                    }
                    AoSource::Unsupported(reason) => return Err(Availability::unsupported(reason)),
                    AoSource::Pending => {
                        return Err(Availability::pending(
                            "camera lighting has not been applied",
                        ));
                    }
                    AoSource::Enabled => {}
                }
                let ao = self.ao.ok_or(Availability::pending(
                    "ambient visibility has no prepared attachment",
                ))?;
                source_frame = self.ao_frame.filter(|&encoded| encoded == frame).ok_or(
                    Availability::pending(
                        "ambient visibility has not been resolved for this frame",
                    ),
                )?;
                let texture = &ao.screen_space_ambient_occlusion_texture;
                if !self.main_size.cmple(UVec2::new(texture.texture.width(), texture.texture.height())).all()
                {
                    return Err(Availability::unsupported(
                        "ambient visibility does not cover the main render extent",
                    ));
                }
                vec![(2, &*texture.default_view), (3, self.depth()?)]
            }
            mode => {
                let textures = self.deferred_depth()?;
                if let Some(slot) = mode.slot() {
                    let diagnostic = self.diagnostic.ok_or(Availability::pending(
                        "instrumented deferred draw has not been prepared",
                    ))?;
                    let output = diagnostic
                        .result
                        .as_ref()
                        .map_err(|error| deferred::producer_error(*error))?
                        .as_ref()
                        .filter(|output| output.frame == frame)
                        .ok_or(Availability::pending(
                            "instrumented deferred draw did not write this frame",
                        ))?;
                    if mode == Mode::GiCoverage {
                        let binding = diagnostic
                            .irradiance
                            .as_ref()
                            .and_then(|capture| capture.prepared.as_ref())
                            .filter(|(prepared_frame, _)| *prepared_frame == frame)
                            .map(|(_, binding)| binding)
                            .ok_or(Availability::pending(
                                "current deferred irradiance bindings are not prepared",
                            ))?;
                        gi = Some(deferred::gi_receipt(
                            request.eye,
                            output.uses_irradiance_volumes,
                            self.publication,
                            self.probes,
                            binding,
                        )?);
                    }
                    producer = Some(Producer {
                        words: &output.words,
                        stride: diagnostic.stride,
                        offset: diagnostic.offsets[slot],
                        requires_lit_material: Mode::LIGHTING.contains(&mode)
                            || matches!(mode, Mode::Roughness | Mode::Metallic | Mode::ShadingNormal),
                    });
                }
                textures
            }
        };
        Ok(Source {
            textures,
            frame: source_frame,
            producer,
            gi,
            terrain: None,
        })
    }

    fn surface(
        &self,
        request: &ExtractedRequest,
        mode: Mode,
        frame: u32,
        terrain: Option<&'a Result<bevy_pbr::GeometryDiagnosticRaster, Availability>>,
    ) -> Result<Source<'a>, Availability> {
        let deferred = self.source(request, mode, frame);
        let raster = match terrain {
            Some(Ok(raster)) => raster,
            Some(Err(error)) if error.status == Status::Pending => return Err(*error),
            Some(Err(error)) if deferred.is_err() => return Err(*error),
            _ => return deferred,
        };
        let mut source = match deferred {
            Ok(source) => source,
            Err(error) if error.status == Status::Unsupported => Source {
                textures: Vec::new(),
                frame,
                producer: None,
                gi: None,
                terrain: None,
            },
            Err(error) => return Err(error),
        };
        let material = if mode == Mode::ShadingNormal {
            raster.secondary.as_ref().unwrap_or(&raster.color)
        } else {
            &raster.color
        };
        let modes = &request.request.modes;
        source.terrain = Some(TerrainSource {
            material,
            depth: self.depth()?,
            marker_in_red: !modes.contains(&Mode::BaseColor) && !modes.contains(&Mode::ShadingNormal),
        });
        Ok(source)
    }
}

fn read_frame(
    view_query: ViewQuery<DiagnosticView>,
    mut exchange: ResMut<Exchange>,
    mut pipelines: Local<Pipelines>,
    frame: Res<FrameCount>,
    cache: Res<PipelineCache>,
    id_source: IdSource,
    unrelated_probe: Option<Res<UnrelatedShaderProbe>>,
    ao_receipt: Option<Res<AmbientOcclusionDiagnostic>>,
    deferred_receipt: Option<Res<DeferredFrameDiagnostic>>,
    publication: Option<Res<crate::rtgi::Published>>,
    geometry_outputs: Res<geometry::Outputs>,
    submitted_geometry: Option<Res<bevy::render::render_phase::SubmittedGeometry>>,
    gpu_images: Res<RenderAssets<GpuImage>>,
    mut egui_bindings: Option<ResMut<EguiTextureBindGroups>>,
    mut ctx: RenderContext,
) {
    let Some(request) = exchange.request.as_ref() else {
        return;
    };
    let render_eye = view_query.entity();
    let (
        view,
        camera,
        target,
        depth,
        prepass,
        ao,
        jitter,
        resolution,
        color_space,
        deferred,
        view_uniform,
        probes,
        skip_deferred,
        (shadow_bindings, mirror_link),
    ) = view_query.into_inner();
    if view.retained_view_entity != RetainedViewEntity::new(request.eye.into(), None, 0) {
        return;
    }
    let (Some(target_size), Some(size)) =
        (camera.physical_target_size, camera.physical_viewport_size)
    else {
        return;
    };
    if size.min_element() == 0 || target_size.min_element() == 0 {
        return;
    }
    let viewport = view.viewport;
    let preview = request.request.preview.as_ref();
    let capture_matches = preview.is_none_or(|preview| preview.viewport.matches(request.eye, target_size, viewport));
    if let Some(preview) = preview.filter(|_| !capture_matches) {
        debug!(request = request.request.id, generation = preview.generation, ?viewport, ?target_size,
            expected = ?preview.viewport, "editor view viewport has not reached the render world");
    }
    let main_size = resolution.map_or(viewport.zw(), |resolution| resolution.0);
    let mut clip = view.clip_from_view;
    if let Some(jitter) = jitter {
        jitter.jitter_projection(&mut clip, main_size.as_vec2());
    }
    let inputs = Inputs {
        target,
        depth,
        prepass,
        ao,
        ao_frame: ao_receipt
            .as_deref()
            .and_then(|receipt| receipt.encoded_frame),
        deferred,
        skip_deferred,
        diagnostic: deferred_receipt.as_deref(),
        publication: publication.as_deref(),
        probes,
        prepass_readiness: if request.prepass_needed {
            if view_uniform {
                id_source.ready(&cache, &view.retained_view_entity, deferred)
            } else {
                Err(Availability::pending(
                    "current camera prepass view uniform is unavailable",
                ))
            }
        } else {
            Ok(())
        },
        viewport,
        main_size,
    };
    let aperture = request.aperture.filter(|aperture| {
        id_source.draws_aperture(&cache, &view.retained_view_entity, aperture.entity)
    });
    if request.prepass_needed {
        debug!(render_frame = frame.0, visible = ?request.aperture, qualified = aperture.is_some(),
            "render diagnostic aperture source");
    }
    let world_from_view = view.world_from_view.to_matrix();
    let clip_to_view = clip.inverse();
    let params = Params {
        viewport,
        extents: main_size.extend(target_size.x).extend(target_size.y),
        clip_to_view,
        world_from_view,
        color_space: UVec4::new(
            match ResolvedCompositingSpace::space(color_space) {
                Some(CompositingSpace::Srgb) => 1,
                Some(CompositingSpace::Oklab) => 2,
                _ => 0,
            },
            u32::from(view.clip_from_view.w_axis.w == 1.),
            0,
            0,
        ),
        world_from_clip: world_from_view * clip_to_view,
        eye: world_from_view.w_axis,
        aperture_origin: aperture.map_or(Vec4::ZERO, |aperture| aperture.origin.extend(1.)),
        aperture_right: aperture.map_or(Vec4::ZERO, |aperture| aperture.right_extent),
        aperture_up: aperture.map_or(Vec4::ZERO, |aperture| aperture.up_extent),
        probe: UVec4::ZERO,
    };
    let mut uniforms = Uniforms::default();
    let mut presented = Vec::new();
    if let Some(active) = &exchange.active {
        let matches_eye = active.space == request.space && active.viewport.matches(request.eye, target_size, viewport);
        for &(mode, output) in &active.outputs {
            let availability = if matches_eye {
                inputs.source(request, mode, frame.0).and_then(|source| {
                    if let Some(output) = output {
                        let image = display_image(output, &gpu_images, egui_bindings.as_deref())?;
                        encode_direct(&mut ctx, &mut pipelines, &params, &mut uniforms, mode, &source, image, active.ranges, false)?;
                    }
                    Ok(Availability::READY)
                }).unwrap_or_else(|status| status)
            } else {
                Availability::pending("viewport or space has not reached the render eye")
            };
            if availability.status == Status::Ready {
                debug!(render_frame = frame.0, mode = mode.code(), eye = ?world_from_view.w_axis,
                    "encoded current Editor channel image");
            } else if let Some(output) = output
                && let Some(bindings) = egui_bindings.as_deref_mut()
            {
                // The main-world paint list was built before render readiness
                // was known. Hide this tile for this composition only, so an
                // obsolete texture cannot cover the current ordinary scene.
                bindings.0.remove(&EguiTextureId::User(output.user_texture));
            }
            presented.push(preview::Presented { generation: active.generation, frame: frame.0, mode, availability });
        }
    }
    if request.request.id == 0 || !capture_matches {
        exchange.presented = presented;
        return;
    }
    let mut out = Readback {
        frame: Frame {
            request: request.request.id,
            frame: frame.0,
            camera: CameraAtFrame {
                name: "MainEye",
                entity: request.eye.to_bits(),
                space: request.space.clone(),
                world_from_view: view.world_from_view.to_matrix().to_cols_array_2d(),
                clip_from_view: clip.to_cols_array_2d(),
                target_size: target_size.to_array(),
                viewport_origin: viewport.xy().to_array(),
                viewport_size: viewport.zw().to_array(),
                main_pass_size: main_size.to_array(),
                exposure: camera.exposure,
            },
            placement: request.placement,
            selected_placement: request.selection.as_ref().and_then(|selection| selection.placement.clone()),
            planes: Vec::new(),
            timing: None,
            world: None,
            preview: preview.cloned(),
        },
        maps: Vec::new(),
        world: None,
        timing: request
            .timing
            .then(|| super::geometry_timing::Pending::new(frame.0, request.eye)),
    };
    let mut modes = request.request.modes.clone();
    let scene_backdrop = modes.iter().any(|mode| mode.spatial());
    if scene_backdrop && !modes.contains(&Mode::Final) {
        modes.push(Mode::Final);
    }
    if request.implicit_id {
        modes.push(Mode::Id);
    }
    let observed = submitted_geometry.as_ref().map(|geometry| geometry.take());
    let producers = observed.as_ref().zip(request.world.as_ref()).map(|((passes, reflection), world)| {
        producers::Inputs {
            eye: request.eye,
            render_eye,
            frame: frame.0,
            shadow_bindings,
            mirror_link,
            passes,
            reflection,
            world,
        }
    });
    let geometry::Rendered { mut geometry, terrain } = geometry_outputs.take();
    let mut scratch = None;
    for mode in modes {
        let index = out.frame.planes.len();
        let mut plane = Plane {
            mode,
            availability: Availability::READY,
            source_frame: None,
            gi: None,
            terrain_source_availability: None,
            geometry: None,
            producer: None,
            words: Vec::new(),
        };
        if mode.world() && !mode.producer_image() {
            plane.availability = Availability::pending("open-world observer has no current receipt");
            out.frame.planes.push(plane);
            continue;
        }
        let mut raster = None;
        let produced;
        let source = if mode.producer_image() {
            produced = producers.as_ref()
                .ok_or(Availability::pending("producer observation has not reached the render world"))
                .and_then(|inputs| inputs.source(mode, request.request.shadow));
            produced.as_ref().map(|source| {
                plane.producer = Some(source.receipt);
                Source {
                    textures: vec![(if mode == Mode::ShadowLod { 3 } else { 2 }, &*source.texture)],
                    frame: source.frame,
                    producer: None,
                    gi: None,
                    terrain: None,
                }
            }).map_err(|status| *status)
        } else if mode.geometry().is_some() {
            if let Some(index) = geometry.iter().position(|(source, _)| *source == mode) {
                let (_, output) = geometry.swap_remove(index);
                plane.geometry = Some(output.receipt);
                raster = Some(output.result);
                raster.as_ref().expect("geometry raster").as_ref().map(|raster| Source {
                    textures: std::iter::once((2, &*raster.color))
                        .chain(raster.secondary.as_ref().map(|coverage| (8, &**coverage)))
                        .collect(),
                    frame: frame.0,
                    producer: None,
                    gi: None,
                    terrain: None,
                }).map_err(|availability| *availability)
            } else {
                Err(Availability::pending("main eye geometry replay did not run"))
            }
        } else if mode.terrain_surface() {
            plane.terrain_source_availability = terrain.as_ref().map(|terrain| {
                terrain.as_ref().map_or_else(|error| *error, |_| Availability::READY)
            });
            inputs.surface(request, mode, frame.0, terrain.as_ref())
        } else {
            inputs.source(request, mode, frame.0)
        };
        let result = source.and_then(|source| {
            let display = match preview {
                Some(preview) => preview
                    .outputs
                    .iter()
                    .find(|(output, _)| *output == mode)
                    .map(|&(_, target)| {
                        let image = display_image(target, &gpu_images, egui_bindings.as_deref())?;
                        Ok((image, preview.ranges))
                    })
                    .transpose()?,
                None => None,
            };
            let mute = scene_backdrop && mode == Mode::Final;
            let mut output = Output::new(mode, preview, display, mute);
            if let Some(preview) = preview.filter(|_| preview::current_camera(mode)) {
                if let Some((image, range)) = display {
                    encode_direct(&mut ctx, &mut pipelines, &params, &mut uniforms, mode, &source, image, range, mute)?;
                }
                output = preview.pixel.filter(|_| !mute).map_or(Output::None, Output::Probe);
            }
            let mapping = if let Some((image, _)) = display.filter(|_| preview::selected_points(mode)) {
                point_preview::encode(&mut ctx, &mut pipelines, &params, &mut uniforms, mode, &source, image, preview.and_then(|preview| preview.pixel))?
            } else {
                encode(&mut ctx, &mut pipelines, &params, &mut uniforms, &mut scratch, mode, &source, output, camera.exposure)?
            };
            if let Some(map) = mapping {
                out.maps.push((index, map));
            }
            plane.source_frame = Some(source.frame);
            plane.gi = source.gi;
            Ok(())
        });
        if let Err(availability) = result {
            plane.availability = availability;
        }
        drop(raster);
        if mode == Mode::Id
            && let Some(probe) = unrelated_probe.as_deref()
        {
            let unrelated_waiting = cache
                .waiting_pipelines()
                .any(|pending| pending == probe.0.id());
            info!(render_frame = frame.0, unrelated_waiting, status = ?plane.availability.status,
                "render diagnostic prepass scope proof");
        }
        out.frame.planes.push(plane);
    }
    if let Some(inputs) = exchange.request.as_mut().and_then(|request| request.world.take())
        && let Some((passes, reflection)) = observed
    {
        out.world = Some(world::Pending::begin(inputs, passes, reflection, render_eye, frame.0, &mut ctx));
    }
    debug!(
        request = out.frame.request,
        render_frame = out.frame.frame,
        ?viewport,
        ?target_size,
        live_generation = out.frame.preview.as_ref().map(|preview| preview.generation),
        mapped_planes = out.maps.len(),
        scene_backdrop,
        "encoded render diagnostic request"
    );
    exchange.presented = presented;
    exchange.in_flight = Some(out);
    exchange.request = None;
}

#[derive(Clone, Copy)]
enum Output<'a> {
    None,
    Full,
    Display {
        image: &'a wgpu::Texture,
        range: DisplayRanges,
        probe: Option<UVec2>,
        mute: bool,
    },
    Probe(UVec2),
}

impl<'a> Output<'a> {
    fn new(
        mode: Mode,
        preview: Option<&preview::Request>,
        display: Option<(&'a wgpu::Texture, DisplayRanges)>,
        mute: bool,
    ) -> Self {
        match (preview, display) {
            (Some(preview), Some((image, range))) if !preview::selected_points(mode) => {
                Self::Display {
                    image,
                    range,
                    probe: if mute { None } else { preview.pixel },
                    mute,
                }
            }
            (Some(preview), None) => {
                preview.pixel.map_or(Self::None, Self::Probe)
            }
            _ => Self::Full,
        }
    }
}

#[derive(Default)]
struct Uniforms {
    full: Option<wgpu::Buffer>,
    probe: Option<wgpu::Buffer>,
}

fn display_image<'a>(
    target: preview::Target,
    images: &'a RenderAssets<GpuImage>,
    egui_bindings: Option<&EguiTextureBindGroups>,
) -> Result<&'a wgpu::Texture, Availability> {
    images.get(target.image)
        .filter(|_| egui_bindings.is_some_and(|bindings| bindings.contains_key(&EguiTextureId::User(target.user_texture))))
        .map(|image| &*image.texture)
        .ok_or(Availability::pending("diagnostic display texture is preparing"))
}

fn frame_uniform<'a>(
    device: &wgpu::Device,
    buffer: &'a mut Option<wgpu::Buffer>,
    params: &Params,
    pixel: Option<UVec2>,
) -> &'a wgpu::Buffer {
    buffer.get_or_insert_with(|| {
        let mut params = *params;
        if let Some(pixel) = pixel {
            params.probe = pixel.extend(1).extend(0);
        }
        let mut data = UniformBuffer::new(Vec::new());
        data.write(&params).expect("fixed render diagnostic uniforms");
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("render diagnostic parameters"),
            contents: data.as_ref(),
            usage: wgpu::BufferUsages::UNIFORM,
        })
    })
}

fn encode_direct(
    ctx: &mut RenderContext,
    pipelines: &mut Pipelines,
    params: &Params,
    uniforms: &mut Uniforms,
    mode: Mode,
    source: &Source,
    image: &wgpu::Texture,
    ranges: DisplayRanges,
    mute: bool,
) -> Result<(), Availability> {
    let device = ctx.render_device().wgpu_device();
    let groups = UVec2::new(image.width().div_ceil(8), image.height().div_ceil(8));
    if groups.max_element() > device.limits().max_compute_workgroups_per_dimension {
        return Err(Availability::unsupported("diagnostic tile exceeds this device's dispatch limits"));
    }
    let uniform = frame_uniform(device, &mut uniforms.full, params, None);
    let display = (mode != Mode::Id).then(|| display_parameters(device, mode, 0.0, ranges, mute));
    let output = image.create_view(&wgpu::TextureViewDescriptor {
        usage: Some(wgpu::TextureUsages::STORAGE_BINDING),
        ..default()
    });
    let mut entries = Vec::with_capacity(2 + source.textures.len());
    entries.push(wgpu::BindGroupEntry { binding: 0, resource: uniform.as_entire_binding() });
    if let Some(display) = &display {
        entries.push(wgpu::BindGroupEntry { binding: 9, resource: display.as_entire_binding() });
    }
    entries.push(wgpu::BindGroupEntry { binding: 10, resource: wgpu::BindingResource::TextureView(&output) });
    entries.extend(source.textures.iter().map(|&(binding, view)| wgpu::BindGroupEntry { binding, resource: wgpu::BindingResource::TextureView(view) }));
    let pipeline = pipelines.pipeline(device, mode, true);
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("render diagnostic direct display attachments"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &entries,
    });
    let diagnostics = ctx.diagnostic_recorder();
    let encoder = ctx.command_encoder();
    let diagnostics = diagnostics.as_deref();
    let span = diagnostics.time_span(encoder, match mode {
        Mode::Final => "render_debug_display_final",
        Mode::Depth => "render_debug_display_depth",
        Mode::Id => "render_debug_display_id",
        _ => unreachable!("direct diagnostic display"),
    });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("render diagnostic direct display"), ..default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(groups.x, groups.y, 1);
    }
    span.end(encoder);
    Ok(())
}

fn encode(
    ctx: &mut RenderContext,
    pipelines: &mut Pipelines,
    params: &Params,
    uniforms: &mut Uniforms,
    scratch: &mut Option<wgpu::Buffer>,
    mode: Mode,
    source: &Source,
    output: Output,
    exposure: f32,
) -> Result<Option<Mapping>, Availability> {
    if matches!(output, Output::None) { return Ok(None); }
    let device = ctx.render_device().wgpu_device();
    let size = params.viewport.zw();
    let word_bytes = mode.words() * 4;
    let groups = match output {
        Output::Probe(_) => UVec2::ONE,
        _ => UVec2::new(size.x.div_ceil(8), size.y.div_ceil(8)),
    };
    let bytes = match output {
        Output::Probe(_) => word_bytes,
        _ => u64::from(size.x) * u64::from(size.y) * word_bytes,
    };
    let limits = device.limits();
    if bytes > limits.max_buffer_size
        || bytes > u64::from(limits.max_storage_buffer_binding_size)
        || groups.max_element() > limits.max_compute_workgroups_per_dimension
    {
        return Err(Availability::unsupported(
            "diagnostic image exceeds this device's sample buffer limits",
        ));
    }
    let (uniform, pixel) = match output {
        Output::Probe(pixel) => (&mut uniforms.probe, Some(pixel)),
        _ => (&mut uniforms.full, None),
    };
    let uniform = frame_uniform(device, uniform, params, pixel);
    if scratch.as_ref().is_none_or(|buffer| buffer.size() < bytes) {
        *scratch = Some(device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("render diagnostic samples"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        }));
    }
    let samples = scratch
        .as_ref()
        .expect("diagnostic input size has been checked");
    let display = if let Output::Display {
        image, range, mute, ..
    } = output
    {
        let bindings = prepare_display(
            device, pipelines, mode, exposure, uniform, samples, image, range, mute,
        );
        Some((bindings, UVec2::new(image.width().div_ceil(8), image.height().div_ceil(8))))
    } else {
        None
    };
    let terrain_pass = source.terrain.as_ref().map(|terrain| {
        let pipeline = pipelines.terrain(device, mode == Mode::GeometricNormal).clone();
        let contents = [
            u32::from(!source.textures.is_empty()),
            u32::from(terrain.marker_in_red),
            0,
            0,
        ].map(u32::to_le_bytes).concat();
        let flags = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("terrain diagnostic flags"),
            contents: &contents,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("terrain diagnostic attachments"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: uniform.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: samples.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(terrain.material) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(terrain.depth) },
                wgpu::BindGroupEntry { binding: 7, resource: flags.as_entire_binding() },
            ],
        });
        (pipeline, group)
    });
    let primary_pass = (!source.textures.is_empty()).then(|| {
    let pipeline = pipelines.get(device, mode).clone();
    let mut entries = vec![
        wgpu::BindGroupEntry {
            binding: 0,
            resource: uniform.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 1,
            resource: samples.as_entire_binding(),
        },
    ];
    entries.extend(
        source
            .textures
            .iter()
            .map(|&(binding, view)| wgpu::BindGroupEntry {
                binding,
                resource: wgpu::BindingResource::TextureView(view),
            }),
    );
    let producer_params = source.producer.as_ref().map(|producer| {
        let fields = [
            producer.stride,
            producer.offset,
            mode.words() as u32,
            u32::from(producer.requires_lit_material),
        ];
        let contents = fields.map(u32::to_le_bytes).concat();
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("deferred diagnostic channel"),
            contents: &contents,
            usage: wgpu::BufferUsages::UNIFORM,
        })
    });
    if let (Some(producer), Some(producer_params)) = (&source.producer, &producer_params) {
        entries.extend([
            wgpu::BindGroupEntry {
                binding: 6,
                resource: producer.words.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 7,
                resource: producer_params.as_entire_binding(),
            },
        ]);
    }
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("render diagnostic attachments"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &entries,
    });
    (pipeline, group)
    });
    let read = match output {
        Output::Display {
            probe: Some(pixel), ..
        } => Some((
            (u64::from(pixel.y) * u64::from(size.x) + u64::from(pixel.x)) * word_bytes,
            word_bytes,
        )),
        Output::Display { probe: None, .. } => None,
        _ => Some((0, bytes)),
    };
    let read = read.map(|(start, length)| {
        (
            start,
            length,
            staging_buffer(device, length),
        )
    });
    let diagnostics = ctx.diagnostic_recorder();
    let encoder = ctx.command_encoder();
    let diagnostics = diagnostics.as_deref();
    let span = diagnostics.time_span(
        encoder,
        match (mode, output) {
            (Mode::ShadowLod, _) => "render_debug_caster_samples",
            (Mode::ReflectionLod | Mode::ScreenReflectionSource, _) => "render_debug_reflection_export_samples",
            (_, Output::Display { .. }) => "render_debug_preview_samples",
            _ => "render_debug_readback",
        },
    );
    if mode.producer_image() {
        let display_count = usize::from(display.is_some());
        debug!(mode = mode.code(), source_frame = source.frame, ?size, ?groups,
            sample_bytes = bytes, readback_bytes = read.as_ref().map_or(0, |(_, bytes, _)| *bytes),
            displays = display_count, "encoded diagnostic producer samples");
    }
    for (pipeline, group) in primary_pass.iter().chain(terrain_pass.iter()) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("render diagnostic readback"),
            ..default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, group, &[]);
        pass.dispatch_workgroups(groups.x, groups.y, 1);
    }
    if let Some((start, length, staging)) = &read {
        encoder.copy_buffer_to_buffer(samples, *start, staging, 0, *length);
    }
    span.end(encoder);
    if let Some(((pipeline, group), groups)) = display {
        let name = if mode.producer_image() { "render_debug_producer_display" } else { "render_debug_display" };
        let span = diagnostics.time_span(encoder, name);
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("render diagnostic display"),
                ..default()
            });
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(groups.x, groups.y, 1);
        }
        span.end(encoder);
    }
    let Some((_, _, staging)) = read else {
        return Ok(None);
    };
    Ok(Some(map_staging(encoder, staging)))
}

fn staging_buffer(device: &wgpu::Device, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("render diagnostic staging"),
        size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    })
}

fn map_staging(encoder: &mut wgpu::CommandEncoder, staging: wgpu::Buffer) -> Mapping {
    let result = Arc::new(Mutex::new(None));
    let return_slot = result.clone();
    let staging_for_map = staging.clone();
    encoder.map_buffer_on_submit(&staging, wgpu::MapMode::Read, .., move |mapped| {
        let data = mapped.map_err(|_| ()).and_then(|()| {
            let range = staging_for_map
                .slice(..)
                .get_mapped_range()
                .map_err(|_| ())?;
            Ok(range
                .chunks_exact(4)
                .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
                .collect())
        });
        if data.is_ok() {
            staging_for_map.unmap();
        }
        *return_slot.lock().expect("GPU callback does not unwind") = Some(data);
    });
    result
}

fn display_parameters(
    device: &wgpu::Device,
    mode: Mode,
    exposure: f32,
    range: DisplayRanges,
    mute: bool,
) -> wgpu::Buffer {
    let encoding: u32 = match mode {
        Mode::Final if mute => 13,
        Mode::Final => 0,
        Mode::Depth => 1,
        Mode::Id => 2,
        Mode::Ao => 3,
        Mode::BaseColor => 4,
        Mode::GeometricNormal | Mode::ShadingNormal => 5,
        Mode::Direct | Mode::Indirect => 6,
        Mode::Roughness | Mode::Metallic | Mode::GiCoverage => 7,
        Mode::Shadow => 8,
        Mode::Wireframe => 9,
        Mode::VertexColor => 10,
        Mode::Vertices => 16,
        Mode::VertexNormals => 17,
        Mode::TriangleDensity => 11,
        Mode::Overdraw => 12,
        Mode::ShadowLod => 14,
        Mode::ReflectionLod | Mode::ScreenReflectionSource => 15,
        _ => unreachable!("preview image uses GPU pixel visualization"),
    };
    let [minimum, maximum] = range.endpoints(mode).unwrap_or_default();
    let contents = [
        encoding,
        mode.words() as u32,
        minimum.to_bits(),
        maximum.to_bits(),
        exposure.to_bits(),
    ]
    .map(u32::to_le_bytes)
    .concat();
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("render diagnostic display parameters"),
        contents: &contents,
        usage: wgpu::BufferUsages::UNIFORM,
    })
}

fn prepare_display(
    device: &wgpu::Device,
    pipelines: &mut Pipelines,
    mode: Mode,
    exposure: f32,
    params: &wgpu::Buffer,
    samples: &wgpu::Buffer,
    image: &wgpu::Texture,
    range: DisplayRanges,
    mute: bool,
) -> (wgpu::ComputePipeline, wgpu::BindGroup) {
    let uniform = display_parameters(device, mode, exposure, range, mute);
    let view = image.create_view(&wgpu::TextureViewDescriptor {
        usage: Some(wgpu::TextureUsages::STORAGE_BINDING),
        ..default()
    });
    let pipeline = pipelines.preview(device);
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("render diagnostic display attachments"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: params.as_entire_binding() },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: samples.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 9,
                resource: uniform.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 10,
                resource: wgpu::BindingResource::TextureView(&view),
            },
        ],
    });
    (pipeline.clone(), bind_group)
}
