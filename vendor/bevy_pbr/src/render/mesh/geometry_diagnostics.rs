//! Request-scoped replay of prepared primary geometry.

use core::cell::RefCell;

use bevy_app::App;
use bevy_asset::{AssetServer, Handle};
use bevy_camera::{MainPassResolutionOverride, Viewport};
use bevy_core_pipeline::core_3d::{AlphaMask3d, Opaque3d};
use bevy_render::{
    camera::ExtractedCamera,
    diagnostic::RecordDiagnostics,
    render_phase::{
        AddRenderCommand, BinnedPhaseItem, CachedRenderPipelinePhaseItem, DrawFunctions,
        MeshDrawReceipt, PreparedBinnedItemKind, ViewBinnedRenderPhases,
    },
    renderer::RenderContext,
    settings::WgpuFeatures,
    view::{ExtractedView, ViewDepthStencilTexture},
};
use bevy_shader::{ShaderDefVal, ShaderRef};

use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum GeometryDiagnostic {
    Wireframe,
    Vertices,
    VertexNormals,
    VertexColor,
    TriangleDensity,
    Overdraw,
    TerrainSurface { base_color: bool, shading_normal: bool },
}

impl GeometryDiagnostic {
    pub fn pass(self) -> &'static str {
        match self {
            Self::Wireframe => "diagnostic wireframe replay",
            Self::Vertices => "diagnostic selected vertex replay",
            Self::VertexNormals => "diagnostic selected normal replay",
            Self::VertexColor => "diagnostic vertex color replay",
            Self::TriangleDensity => "diagnostic triangle density replay",
            Self::Overdraw => "diagnostic overdraw replay",
            Self::TerrainSurface { .. } => "diagnostic terrain surface replay",
        }
    }

    pub fn selected(self) -> bool {
        matches!(self, Self::Vertices | Self::VertexNormals)
    }

    pub fn visible_surface(self) -> bool {
        matches!(self, Self::Wireframe | Self::TriangleDensity)
    }

    fn uses_primary_depth(self) -> bool {
        self.visible_surface() || matches!(self, Self::TerrainSurface { .. })
    }

    fn secondary_format(self) -> Option<TextureFormat> {
        match self {
            Self::VertexColor => Some(TextureFormat::R32Float),
            Self::TerrainSurface { base_color: true, shading_normal: true } => {
                Some(TextureFormat::Rgba32Float)
            }
            _ => None,
        }
    }
}

#[derive(Resource)]
struct GeometryShaders {
    diagnostic: Handle<Shader>,
    standard: Handle<Shader>,
    streamed_terrain: Handle<Shader>,
    procedural_grass: [Handle<Shader>; 2],
}

pub fn install_geometry_diagnostics(
    app: &mut App,
    streamed_terrain: Handle<Shader>,
    procedural_grass: [Handle<Shader>; 2],
) {
    embedded_asset!(app, "geometry_diagnostics.wesl");
    let diagnostic = load_embedded_asset!(app, "geometry_diagnostics.wesl");
    let ShaderRef::Path(path) = StandardMaterial::fragment_shader() else {
        unreachable!("StandardMaterial file shader");
    };
    let standard = app.world().resource::<AssetServer>().load(path);
    app.sub_app_mut(RenderApp)
        .insert_resource(GeometryShaders {
            diagnostic,
            standard,
            streamed_terrain,
            procedural_grass,
        })
        .add_render_command::<Opaque3d, selection_depth::DrawSelectedForward>()
        .add_render_command::<AlphaMask3d, selection_depth::DrawSelectedForward>();
}

#[derive(Default)]
pub struct GeometryDiagnosticReplay {
    variants: RefCell<HashMap<(CachedRenderPipelineId, GeometryDiagnostic), Variant>>,
    rows: SelectionDepthPipelines,
}

#[derive(Clone, Copy)]
enum Variant {
    Pipeline(CachedRenderPipelineId),
    Material,
    Topology,
    Depth,
}

#[derive(Default)]
pub struct GeometryDiagnosticCommands {
    pub forward_commands: u64,
    pub deferred_commands: u64,
    pub direct_commands: u64,
    pub indirect_calls: u64,
    pub indexed_indirect_calls: u64,
    pub selected_resolved_parts: usize,
    pub material_exclusions: u64,
    pub topology_exclusions: u64,
    pub depth_exclusions: u64,
    pub pipeline_failures: u64,
    pub pipeline_pending: u64,
}

pub struct GeometryDiagnosticRaster {
    pub color: TextureView,
    pub secondary: Option<TextureView>,
    pub selected_meshes: Vec<MeshDrawReceipt>,
    pub static_scene_route: &'static str,
    pub commands: GeometryDiagnosticCommands,
    pub encode_us: u64,
    pub maximum_exact_count: Option<u32>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "private raster target and current view draw preparation"
)]
pub fn replay_geometry_diagnostic(
    world: &World,
    eye: Entity,
    view: &ExtractedView,
    camera: &ExtractedCamera,
    resolution: Option<&MainPassResolutionOverride>,
    main_depth: &ViewDepthStencilTexture,
    mode: GeometryDiagnostic,
    selection: &[SelectionDepthDraw],
    replay: &mut GeometryDiagnosticReplay,
    ctx: &mut RenderContext<'_, '_>,
) -> Result<GeometryDiagnosticRaster, &'static str> {
    let _span = tracing::info_span!("geometry_diagnostic_replay", mode = ?mode).entered();
    let started = std::time::Instant::now();
    let size = main_depth.texture().size();
    if main_depth.texture().sample_count() != 1 {
        return Err("geometry replay requires a single-sampled primary view");
    }
    let device = world.resource::<RenderDevice>();
    let features = device.features();
    if mode.visible_surface() && !features.contains(WgpuFeatures::SHADER_BARYCENTRICS) {
        return Err("device lacks nonperspective fragment barycentrics");
    }
    let overdraw = mode == GeometryDiagnostic::Overdraw;
    let (format, maximum_exact_count) = if matches!(
        mode,
        GeometryDiagnostic::TerrainSurface { base_color: false, shading_normal: false }
    ) {
        (TextureFormat::R32Float, None)
    } else if !overdraw {
        (TextureFormat::Rgba32Float, None)
    } else if features.contains(WgpuFeatures::FLOAT32_BLENDABLE) {
        (TextureFormat::R32Float, Some(1 << 24))
    } else {
        (TextureFormat::Rgba16Float, Some(1 << 11))
    };
    let texture = |label, format, usage| {
        device
            .create_texture(&TextureDescriptor {
                label: Some(label),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
            .create_view(&TextureViewDescriptor::default())
    };
    let color = texture(
        mode.pass(),
        format,
        TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
    );
    let secondary_format = mode.secondary_format();
    if secondary_format == Some(TextureFormat::Rgba32Float)
        && device.limits().max_color_attachment_bytes_per_sample < 32
    {
        return Err("device cannot attach both float32 terrain surface values");
    }
    let secondary = secondary_format.map(|format| {
        texture(
            "geometry diagnostic secondary output",
            format,
            TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
        )
    });
    let depth = (!overdraw && !mode.uses_primary_depth()).then(|| {
        texture(
            "geometry diagnostic private depth",
            CORE_3D_DEPTH_FORMAT,
            TextureUsages::RENDER_ATTACHMENT,
        )
    });
    let depth_attachment = if mode.uses_primary_depth() {
        if main_depth.texture().format() != CORE_3D_DEPTH_FORMAT {
            return Err("visible geometry replay requires the primary 3D depth format");
        }
        let view = main_depth
            .attachment
            .depth_stencil_views()
            .attachment_view();
        // A replay hit must reproduce the raster depth of the nearest actual
        // opaque surface, including when that surface has no replay variant.
        Some(RenderPassDepthStencilAttachment {
            view,
            depth_ops: None,
            stencil_ops: None,
        })
    } else {
        depth.as_ref().map(|view| RenderPassDepthStencilAttachment {
            view,
            depth_ops: Some(Operations {
                load: LoadOp::Clear(0.),
                store: StoreOp::Discard,
            }),
            stencil_ops: None,
        })
    };
    let primary_attachment = Some(RenderPassColorAttachment {
        view: &color,
        depth_slice: None,
        resolve_target: None,
        ops: Operations {
            // Positive alpha names a covered producer. -1 means missing attribute.
            load: LoadOp::Clear(if overdraw || matches!(mode, GeometryDiagnostic::TerrainSurface { .. }) {
                LinearRgba::NONE.into()
            } else {
                LinearRgba::new(0., 0., 0., -2.).into()
            }),
            store: StoreOp::Store,
        },
    });
    let coverage_attachment = secondary
        .as_ref()
        .map(|view| RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: Operations {
                load: LoadOp::Clear(LinearRgba::NONE.into()),
                store: StoreOp::Store,
            },
        });
    let attachments = [primary_attachment, coverage_attachment];
    let attachments = &attachments[..if secondary.is_some() { 2 } else { 1 }];

    let variants = &replay.variants;
    let counts = RefCell::new(GeometryDiagnosticCommands::default());
    let cache = world.resource::<PipelineCache>();
    let filter = |stock| {
        let variant = *variants
            .borrow_mut()
            .entry((stock, mode))
            .or_insert_with(|| specialize(world, stock, mode, format));
        let mut counts = counts.borrow_mut();
        match variant {
            Variant::Material => counts.material_exclusions += 1,
            Variant::Topology => counts.topology_exclusions += 1,
            Variant::Depth => counts.depth_exclusions += 1,
            Variant::Pipeline(variant) => {
                if let Some(pipeline) = cache.get_render_pipeline(variant) {
                    return Some((variant, pipeline));
                }
                match cache.get_render_pipeline_state(variant) {
                    CachedPipelineState::Err(_) => counts.pipeline_failures += 1,
                    _ => counts.pipeline_pending += 1,
                }
            }
        }
        None
    };
    let packed = mode
        .selected()
        .then(|| selection_depth::prepare_diagnostic_rows(world, eye, selection, &mut replay.rows));

    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
        label: Some(mode.pass()),
        color_attachments: attachments,
        depth_stencil_attachment: depth_attachment,
        ..default()
    });
    let span = diagnostics.pass_span(&mut pass, mode.pass());
    if let Some(viewport) =
        Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution)
    {
        pass.set_camera_viewport(&viewport);
    }
    pass.filter_diagnostic_pipelines(&filter);
    pass.start_draw_census();
    if mode.selected() {
        pass.collect_mesh_draw_receipts();
    }

    let mut forward_commands = 0;
    let mut selected_resolved_parts = 0;
    let result = if let Some(packed) = &packed {
        selection_depth::replay_diagnostic_rows(
            world,
            eye,
            view,
            selection,
            packed,
            &replay.rows,
            &mut pass,
        )
        .map(|parts| selected_resolved_parts = parts)
    } else if matches!(mode, GeometryDiagnostic::TerrainSurface { .. }) {
        replay_forward::<Opaque3d>(world, eye, view, &mut pass).map(|()| {
            forward_commands = pass.draw_census().expect("replay census").draws;
        })
    } else {
        replay_forward::<Opaque3d>(world, eye, view, &mut pass)
            .and_then(|_| replay_forward::<AlphaMask3d>(world, eye, view, &mut pass))
            .and_then(|_| {
                forward_commands = pass.draw_census().expect("replay census").draws;
                deferred_static::replay_primary(world, eye, view, &mut pass)
            })
    };
    let census = pass.end_draw_census().expect("replay census");
    let selected_meshes = pass.take_mesh_draw_receipts().unwrap_or_default();
    span.end(&mut pass);
    drop(pass);
    result.map_err(|_| "a prepared primary mesh draw failed to record")?;

    let mut commands = counts.into_inner();
    commands.forward_commands = forward_commands;
    commands.deferred_commands = if mode.selected() {
        0
    } else {
        census.draws - forward_commands
    };
    commands.direct_commands = census.direct_draws;
    commands.indirect_calls = census.draws - census.direct_draws;
    commands.indexed_indirect_calls = census.indexed_indirect_draws;
    commands.selected_resolved_parts = selected_resolved_parts;
    Ok(GeometryDiagnosticRaster {
        color,
        secondary,
        selected_meshes,
        static_scene_route: deferred_static::gpu_scene::diagnostic_route(world, eye),
        commands,
        encode_us: started.elapsed().as_micros() as u64,
        maximum_exact_count,
    })
}

fn replay_forward<'w, P: BinnedPhaseItem + CachedRenderPipelinePhaseItem>(
    world: &'w World,
    eye: Entity,
    view: &ExtractedView,
    pass: &mut TrackedRenderPass<'w>,
) -> Result<(), bevy_render::render_phase::DrawError> {
    if let Some(phase) = world
        .resource::<ViewBinnedRenderPhases<P>>()
        .get(&view.retained_view_entity)
    {
        let draw = world
            .resource::<DrawFunctions<P>>()
            .read()
            .id::<DrawMaterial>();
        phase.render_filtered(pass, world, eye, |item, kind| {
            core::ops::ControlFlow::Continue(
                item.draw_function() == draw || replay_grass_item(world, item, kind),
            )
        })?;
    }
    Ok(())
}

/// Only the exact registered grass shader pair may opt its custom phase item
/// into replay. Forward prepass and shadow phases are not visited here.
pub(super) fn replay_grass_item(
    world: &World,
    item: &(impl BinnedPhaseItem + CachedRenderPipelinePhaseItem),
    kind: PreparedBinnedItemKind,
) -> bool {
    if kind != PreparedBinnedItemKind::NonMesh {
        return false;
    }
    let base = world
        .resource::<PipelineCache>()
        .get_render_pipeline_descriptor(item.cached_pipeline());
    is_grass(world.resource::<GeometryShaders>(), base)
}

fn is_grass(shaders: &GeometryShaders, base: &RenderPipelineDescriptor) -> bool {
    shaders.procedural_grass.contains(&base.vertex.shader)
        && base.fragment.as_ref().is_some_and(|fragment| fragment.shader == base.vertex.shader)
}

fn specialize(
    world: &World,
    stock: CachedRenderPipelineId,
    mode: GeometryDiagnostic,
    format: TextureFormat,
) -> Variant {
    let cache = world.resource::<PipelineCache>();
    let shaders = world.resource::<GeometryShaders>();
    let base = cache.get_render_pipeline_descriptor(stock);
    let Some(fragment) = &base.fragment else {
        return Variant::Material;
    };
    let standard_vertex = base.vertex.shader == world.resource::<MeshPipeline>().shader
        || base.vertex.shader == world.resource::<PrepassPipeline>().default_prepass_shader;
    let standard = fragment.shader == shaders.standard && standard_vertex;
    let terrain = base.vertex.shader == shaders.streamed_terrain
        && fragment.shader == shaders.streamed_terrain
        && base.vertex.shader_defs.iter().any(|def| {
            matches!(def, ShaderDefVal::Bool(name, true) if name == "WILDERNESS_STREAMED")
        })
        && !base.vertex.shader_defs.iter().any(|def| {
            matches!(def, ShaderDefVal::Bool(name, true) if name == "PREPASS_PIPELINE")
        });
    let grass = is_grass(shaders, base);
    let known_opaque = (mode.visible_surface() || mode == GeometryDiagnostic::Overdraw)
        && (terrain || grass);
    let terrain_surface = matches!(mode, GeometryDiagnostic::TerrainSurface { .. });
    if if terrain_surface { !terrain } else { !standard && !known_opaque } {
        tracing::debug!(target: "bevy_pbr::geometry_diagnostics",
            pipeline = ?base.label,
            vertex = ?base.vertex.shader.path(),
            fragment = ?fragment.shader.path(),
            "material or vertex shader is outside geometry diagnostics coverage");
        return Variant::Material;
    }
    if base.primitive.topology != PrimitiveTopology::TriangleList {
        return Variant::Topology;
    }
    if base
        .depth_stencil
        .as_ref()
        .is_none_or(|depth| depth.format != CORE_3D_DEPTH_FORMAT)
    {
        return Variant::Depth;
    }

    let mut variant = base.clone();
    variant.label = Some(mode.pass().into());
    let fragment = variant.fragment.as_mut().expect("standard fragment");
    let entry = match mode {
        GeometryDiagnostic::Wireframe => "DIAGNOSTIC_WIRE",
        GeometryDiagnostic::Vertices => "DIAGNOSTIC_VERTICES",
        GeometryDiagnostic::VertexNormals => "DIAGNOSTIC_NORMALS",
        GeometryDiagnostic::VertexColor => "DIAGNOSTIC_COLOR",
        GeometryDiagnostic::TriangleDensity => "DIAGNOSTIC_DENSITY",
        GeometryDiagnostic::Overdraw => "DIAGNOSTIC_OVERDRAW",
        GeometryDiagnostic::TerrainSurface { base_color, shading_normal } => {
            if base_color {
                fragment.shader_defs.push("WILDERNESS_DIAGNOSTIC_BASE_COLOR".into());
            }
            if shading_normal {
                fragment.shader_defs.push("WILDERNESS_DIAGNOSTIC_SHADING_NORMAL".into());
            }
            fragment.entry_point = Some("diagnostic_streamed_surface".into());
            "WILDERNESS_DIAGNOSTIC_SURFACE"
        }
    };
    if !terrain_surface {
        fragment.shader = shaders.diagnostic.clone();
    }
    fragment.shader_defs.push(entry.into());
    if known_opaque {
        // These exact producer fragments have no discard or depth override.
        // Their prepared vertex and raster state already determine coverage.
        fragment.shader_defs.push("DIAGNOSTIC_PRODUCER_OPAQUE".into());
        if mode.visible_surface() {
            fragment.shader_defs.push(if terrain {
                "DIAGNOSTIC_TERRAIN".into()
            } else {
                "DIAGNOSTIC_GRASS".into()
            });
        }
    }
    let mut blend = None;
    match mode {
        GeometryDiagnostic::Vertices | GeometryDiagnostic::VertexNormals => {
            variant.primitive.topology = PrimitiveTopology::PointList;
            variant.primitive.cull_mode = None;
            fragment.shader_defs.push("DIAGNOSTIC_POINTS".into());
        }
        GeometryDiagnostic::Overdraw => {
            variant.depth_stencil = None;
            let add = BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::Add,
            };
            blend = Some(BlendState {
                color: add,
                alpha: add,
            });
        }
        _ => {}
    }
    if let Some(depth) = &mut variant.depth_stencil {
        if mode.uses_primary_depth() {
            depth.depth_write_enabled = Some(false);
            depth.depth_compare = Some(CompareFunction::Equal);
        } else {
            depth.depth_write_enabled = Some(true);
            depth.depth_compare = Some(CompareFunction::GreaterEqual);
            depth.bias = DepthBiasState::default();
        }
    }
    fragment.targets = vec![Some(ColorTargetState {
        format,
        blend,
        write_mask: ColorWrites::ALL,
    })];
    if let Some(format) = mode.secondary_format() {
        fragment.targets.push(Some(ColorTargetState {
            format,
            blend: None,
            write_mask: ColorWrites::ALL,
        }));
    }
    Variant::Pipeline(cache.queue_render_pipeline(variant))
}
