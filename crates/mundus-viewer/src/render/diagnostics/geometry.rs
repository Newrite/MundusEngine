use std::sync::Mutex;

use bevy::{
    camera::MainPassResolutionOverride,
    diagnostic::FrameCount,
    render::{
        camera::ExtractedCamera,
        renderer::{RenderContext, ViewQuery},
        view::{ExtractedView, ViewDepthStencilTexture},
    },
};
use bevy_pbr::{GeometryDiagnosticRaster, GeometryDiagnosticReplay, SelectionDepthDraw};

use super::*;

pub(super) struct Selection {
    pub placement: Option<GeometryPlacement<'static>>,
    pub pending: bool,
    pub draws: Vec<SelectionDepthDraw>,
}

#[derive(Resource, Default)]
pub(super) struct Outputs(Mutex<Rendered>);

#[derive(Default)]
pub(super) struct Rendered {
    pub geometry: Vec<(Mode, Output)>,
    pub terrain: Option<Result<GeometryDiagnosticRaster, Availability>>,
}

pub(super) struct Output {
    pub result: Result<GeometryDiagnosticRaster, Availability>,
    pub receipt: Receipt,
}

#[derive(Serialize)]
pub(super) struct Receipt {
    methodology: &'static str,
    coverage: &'static str,
    pass: &'static str,
    selection: Option<SelectionReceipt>,
    commands: Option<CommandsReceipt>,
    static_scene_route: Option<&'static str>,
    cpu_encode_us: Option<u64>,
    pub maximum_exact_count: Option<u32>,
    pub covered_output_pixels: Option<usize>,
    raster_hit_output_pixels: Option<usize>,
    value_available_output_pixels: Option<usize>,
    pub missing_attribute_output_pixels: Option<usize>,
    visible_output_pixels: Option<VisibleOutputPixels>,
    wire_edge_output_pixels: Option<usize>,
}

/// Positive coverage values written by geometry_diagnostics.wesl for the two
/// depth-qualified channels. Other modes keep their existing payloads.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum VisibleSource {
    StandardMaterial,
    StreamedTerrain,
    ProceduralGrass,
}

impl VisibleSource {
    fn source(self) -> &'static str {
        match self {
            Self::StandardMaterial => "standard_material",
            Self::StreamedTerrain => "streamed_terrain",
            Self::ProceduralGrass => "procedural_grass",
        }
    }

    fn from_tag(tag: f32) -> Option<Self> {
        match tag {
            1. => Some(Self::StandardMaterial),
            2. => Some(Self::StreamedTerrain),
            3. => Some(Self::ProceduralGrass),
            _ => None,
        }
    }
}

#[derive(Default, Serialize)]
struct VisibleOutputPixels {
    standard_material: usize,
    streamed_terrain: usize,
    procedural_grass: usize,
}

impl Receipt {
    pub fn placement_key(&self) -> Option<&str> {
        self.selection.as_ref()?.placement_key.as_deref()
    }
}

#[derive(Serialize)]
struct SelectionReceipt {
    placement_key: Option<String>,
    placement: Option<GeometryPlacement<'static>>,
    parts: Vec<SelectionPart>,
    submitted_meshes: Vec<SelectionMesh>,
}

#[derive(Serialize)]
struct SelectionMesh {
    draw_owner: u64,
    source_mesh: String,
    submitted_mesh: String,
    index_references: u64,
}

#[derive(Serialize)]
struct SelectionPart {
    draw_owner: u64,
    relative_model_row: Option<u32>,
}

#[derive(Serialize)]
struct CommandsReceipt {
    forward: u64,
    deferred: u64,
    direct: u64,
    indirect_calls: u64,
    indexed_indirect_calls: u64,
    selected_resolved_parts: usize,
    excluded_material_calls: u64,
    excluded_topology_calls: u64,
    excluded_depth_layout_calls: u64,
    failed_variant_calls: u64,
    pending_variant_calls: u64,
}

impl Outputs {
    pub fn take(&self) -> Rendered {
        std::mem::take(&mut *self.0.lock().expect("diagnostic render results"))
    }
}

#[expect(clippy::too_many_arguments, reason = "Bevy per-view render system")]
pub(super) fn raster(
    world: &World,
    view: ViewQuery<(
        Entity,
        &ExtractedView,
        &ExtractedCamera,
        &ViewDepthStencilTexture,
        Option<&MainPassResolutionOverride>,
    )>,
    request: Res<super::gpu::Exchange>,
    outputs: Res<Outputs>,
    frame: Res<FrameCount>,
    mut replay: Local<GeometryDiagnosticReplay>,
    mut ctx: RenderContext,
) {
    let Some(request) = &request.request else {
        return;
    };
    let (eye, view, camera, depth, resolution) = view.into_inner();
    if view.retained_view_entity.main_entity.id() != request.eye
        || view.retained_view_entity.auxiliary_entity.is_some()
    {
        return;
    }
    let mut outputs = outputs.0.lock().expect("diagnostic render results");
    outputs.geometry.clear();
    let modes = &request.request.modes;
    let base_color = modes.contains(&Mode::BaseColor);
    let shading_normal = modes.contains(&Mode::ShadingNormal);
    outputs.terrain = (base_color || shading_normal || modes.contains(&Mode::GeometricNormal))
        .then(|| {
            let mode = bevy_pbr::GeometryDiagnostic::TerrainSurface { base_color, shading_normal };
            let raster = bevy_pbr::replay_geometry_diagnostic(
                world, eye, view, camera, resolution, depth, mode, &[], &mut replay, &mut ctx,
            )
            .map_err(Availability::unsupported)?;
            let commands = &raster.commands;
            if commands.pipeline_pending != 0 {
                return Err(Availability::pending("terrain surface shader is preparing"));
            }
            if commands.pipeline_failures != 0 {
                return Err(Availability::new(Status::Failed, Some("terrain surface shader failed")));
            }
            Ok((commands.forward_commands != 0).then_some(raster))
        })
        .and_then(Result::transpose);
    for &mode in &request.request.modes {
        let Some(gpu_mode) = mode.geometry() else {
            continue;
        };
        let selection = gpu_mode
            .selected()
            .then_some(request.selection.as_ref())
            .flatten();
        let mut receipt = Receipt {
            methodology: if gpu_mode.selected() {
                "additional selected-row overlay replay"
            } else {
                "additional prepared primary geometry replay"
            },
            coverage: if gpu_mode.visible_surface() {
                "triangles matching current primary opaque depth: StandardMaterial, streamed terrain and procedural grass"
            } else if gpu_mode == bevy_pbr::GeometryDiagnostic::Overdraw {
                "pre-depth admitted triangle layers: StandardMaterial, streamed terrain and procedural grass"
            } else if gpu_mode.selected() {
                "selected StandardMaterial vertices in x-ray, with private point depth"
            } else {
                "nearest replayed StandardMaterial triangle with private depth"
            },
            pass: gpu_mode.pass(),
            selection: selection.map(|selection| SelectionReceipt {
                placement_key: selection.placement.as_ref()
                    .and_then(GeometryPlacement::key).map(ToString::to_string),
                placement: selection.placement.clone(),
                parts: selection
                    .draws
                    .iter()
                    .map(|draw| SelectionPart {
                        draw_owner: draw.entity.to_bits(),
                        relative_model_row: draw.row,
                    })
                    .collect(),
                submitted_meshes: Vec::new(),
            }),
            commands: None,
            static_scene_route: None,
            cpu_encode_us: None,
            maximum_exact_count: None,
            covered_output_pixels: None,
            raster_hit_output_pixels: None,
            value_available_output_pixels: None,
            missing_attribute_output_pixels: None,
            visible_output_pixels: None,
            wire_edge_output_pixels: None,
        };
        let result = (|| {
            if gpu_mode.selected() {
                let lookup = selection.ok_or(Availability::new(
                    Status::Disabled,
                    Some("select a placement in the Editor"),
                ))?;
                if lookup.pending {
                    return Err(Availability::pending(
                        "selected placement publication has not resolved",
                    ));
                }
                if lookup.draws.is_empty() {
                    return Err(Availability::new(
                        Status::Uncovered,
                        Some("selected placement has no resident draw parts in the current eye"),
                    ));
                }
            }
            if !geometry_buffer_fits(
                mode,
                view.viewport.zw(),
                request.request.preview.is_some(),
                &ctx.render_device().limits(),
            ) {
                return Err(Availability::unsupported(
                    "geometry diagnostic image exceeds this device's sample buffer limits",
                ));
            }
            let started = bevy_pbr::replay_geometry_diagnostic(
                world,
                eye,
                view,
                camera,
                resolution,
                depth,
                gpu_mode,
                selection.map_or(&[] as &[SelectionDepthDraw], |selection| {
                    selection.draws.as_slice()
                }),
                &mut replay,
                &mut ctx,
            )
            .map_err(Availability::unsupported)?;
            receipt.static_scene_route = Some(started.static_scene_route);
            let commands = &started.commands;
            receipt.commands = Some(CommandsReceipt {
                forward: commands.forward_commands,
                deferred: commands.deferred_commands,
                direct: commands.direct_commands,
                indirect_calls: commands.indirect_calls,
                indexed_indirect_calls: commands.indexed_indirect_calls,
                selected_resolved_parts: commands.selected_resolved_parts,
                excluded_material_calls: commands.material_exclusions,
                excluded_topology_calls: commands.topology_exclusions,
                excluded_depth_layout_calls: commands.depth_exclusions,
                failed_variant_calls: commands.pipeline_failures,
                pending_variant_calls: commands.pipeline_pending,
            });
            if let Some(selection) = &mut receipt.selection {
                selection.submitted_meshes = started
                    .selected_meshes
                    .iter()
                    .map(|mesh| SelectionMesh {
                        draw_owner: mesh.entity.id().to_bits(),
                        source_mesh: format!("{:?}", mesh.source),
                        submitted_mesh: format!("{:?}", mesh.emitted),
                        index_references: mesh.index_references,
                    })
                    .collect();
            }
            receipt.maximum_exact_count = started.maximum_exact_count;
            receipt.cpu_encode_us = Some(started.encode_us);
            if commands.pipeline_pending != 0 {
                return Err(Availability::pending(
                    "a geometry replay pipeline is compiling",
                ));
            }
            if commands.pipeline_failures != 0 {
                return Err(Availability::new(
                    Status::Failed,
                    Some("a geometry replay pipeline failed to specialize"),
                ));
            }
            if gpu_mode.selected() && commands.selected_resolved_parts == 0 {
                return Err(Availability::unsupported(
                    "selection has no current opaque or masked StandardMaterial mesh draw",
                ));
            }
            if gpu_mode.selected() && commands.direct_commands == 0 {
                return Err(Availability::unsupported(
                    "selected draws use an unsupported material, topology, or raster depth layout",
                ));
            }
            Ok(started)
        })();
        debug!(render_frame = frame.0, mode = mode.code(), cpu_encode_us = ?receipt.cpu_encode_us,
            status = ?result.as_ref().map(|_| Status::Ready).unwrap_or_else(|a| a.status),
            "geometry diagnostics replay recorded");
        outputs.geometry.push((mode, Output { result, receipt }));
    }
}

pub(super) fn point_owner_bytes(size: UVec2) -> u64 {
    u64::from(size.x) * u64::from(size.y) * 4
}

fn geometry_buffer_fits(mode: Mode, size: UVec2, preview: bool, limits: &wgpu::Limits) -> bool {
    // Selected previews allocate one owner word per physical viewport pixel.
    // Their source replay may have a different main-pass resolution, and the
    // exact export still stages every word in the physical viewport.
    let bytes = if preview && preview::selected_points(mode) {
        point_owner_bytes(size)
    } else {
        point_owner_bytes(size) * mode.words()
    };
    bytes <= limits.max_buffer_size && bytes <= u64::from(limits.max_storage_buffer_binding_size)
}

pub(super) fn sample(plane: &Plane, index: usize) -> Sample {
    let uncovered = |reason| Sample::empty(Availability::new(Status::Uncovered, Some(reason)));
    let value = |offset| f32::from_bits(plane.words[index + offset]);
    let tag = if plane.mode == Mode::Overdraw {
        0.
    } else {
        value(plane.mode.words() as usize - 1)
    };
    match plane.mode {
        Mode::Overdraw => {
            let count = value(0) as u32;
            let availability = if plane
                .geometry
                .as_ref()
                .and_then(|receipt| receipt.maximum_exact_count)
                .is_some_and(|max| count >= max)
            {
                Availability::new(
                    Status::Ready,
                    Some(
                        "additive target reached its integer precision limit, value is a lower bound",
                    ),
                )
            } else {
                Availability::READY
            };
            Sample { availability, ..Sample::new(Value::Count(count)).with_source("aggregate_replay_layers") }
        }
        Mode::Wireframe | Mode::TriangleDensity if VisibleSource::from_tag(tag).is_none() => {
            uncovered("no supported triangle matches the primary opaque depth at this pixel")
        }
        _ if tag == -2. => uncovered("no raster sample from the requested replay at this pixel"),
        _ if tag == -1. => Sample::empty(Availability::new(
            Status::MissingAttribute,
            Some("sampled triangle or vertex lacks the requested attribute"),
        )),
        Mode::TriangleDensity if !value(0).is_finite() || value(0) <= 0. => {
            uncovered("raster barycentrics did not yield a finite positive triangle area")
        }
        Mode::Wireframe | Mode::TriangleDensity => {
            let sample = Sample::new(Value::Scalar(value(0)));
            VisibleSource::from_tag(tag).map_or(sample, |source| sample.with_source(source.source()))
        }
        Mode::Vertices | Mode::VertexNormals => {
            let xyz = [value(0), value(1), value(2)];
            if !xyz.iter().all(|component| component.is_finite())
                || (plane.mode == Mode::VertexNormals
                    && Vec3::from_array(xyz).length_squared() <= 0.)
            {
                uncovered(
                    "vertex transform did not produce a finite nonzero normal or valid position",
                )
            } else {
                Sample::new(Value::Vector(xyz))
            }
        }
        Mode::VertexColor => {
            Sample::new(Value::VertexColor([value(0), value(1), value(2), value(3)]))
        }
        _ => unreachable!("geometry sample"),
    }
}

const POINT_RADIUS: i32 = 3;

pub(super) fn marker_radius(frame: &Frame, plane: &Plane) -> i32 {
    let count = plane
        .geometry
        .as_ref()
        .and_then(|receipt| receipt.covered_output_pixels);
    let [width, height] = frame.size().to_array();
    let area = width as usize * height as usize;
    let marker_width = (2 * POINT_RADIUS + 1) as usize;
    if count.is_some_and(|count| count > area / (marker_width * marker_width)) {
        0
    } else {
        POINT_RADIUS
    }
}

pub(super) fn marker_offsets(radius: i32) -> impl Iterator<Item = (IVec2, u8)> {
    (-radius..=radius)
        .flat_map(move |x| (-radius..=radius).map(move |y| IVec2::new(x, y)))
        .filter_map(move |offset| {
            let distance_squared = offset.length_squared();
            (distance_squared <= radius * radius).then_some((offset, distance_squared as u8))
        })
}

/// Coordinates used by the geometry readback's depth_pixel texture lookup.
pub(super) fn raster_pixel(frame: &Frame, pixel: UVec2) -> Option<UVec2> {
    let size = frame.size();
    if !pixel.cmplt(size).all() {
        return None;
    }
    let fraction = (pixel.as_vec2() + Vec2::splat(0.5)) / size.as_vec2();
    let main_pass_size = UVec2::from_array(frame.camera.main_pass_size);
    let origin = UVec2::from_array(frame.camera.viewport_origin);
    Some(origin + (fraction * main_pass_size.as_vec2()).as_uvec2())
}

pub(super) fn marker_source(frame: &Frame, plane: &Plane, pixel: UVec2) -> UVec2 {
    if !preview::selected_points(plane.mode) {
        return pixel;
    }
    if let Some(request) = &frame.preview {
        if request.pixel == Some(pixel) && let [_, _, _, _, x, y] = plane.words.as_slice() {
            return UVec2::new(*x, *y);
        }
        return pixel;
    }
    marker_offsets(marker_radius(frame, plane))
        .filter_map(|(offset, distance_squared)| {
            let at = (pixel.as_ivec2() + offset).as_uvec2();
            matches!(frame.sample(plane, at).value, Some(Value::Vector(_)))
                .then_some((distance_squared, at))
        })
        .min_by_key(|(distance_squared, at)| (*distance_squared, at.y, at.x))
        .map_or(pixel, |(_, at)| at)
}

pub(super) fn visible_source_at(frame: &Frame, plane: &Plane, pixel: UVec2) -> Option<VisibleSource> {
    let size = frame.size();
    if !matches!(plane.mode, Mode::Wireframe | Mode::TriangleDensity)
        || !pixel.cmplt(size).all()
    {
        return None;
    }
    let texel = (pixel.y as usize * size.x as usize + pixel.x as usize) * plane.mode.words() as usize;
    let tag = f32::from_bits(*plane.words.get(texel + 1)?);
    VisibleSource::from_tag(tag)
}

pub(super) fn qualify_output(plane: &mut Plane) {
    if let Some(receipt) = &mut plane.geometry {
        let mut covered = 0;
        let mut missing = 0;
        let mut available = 0;
        let mut visible = VisibleOutputPixels::default();
        let mut wire_edges = 0;
        let depth_qualified = matches!(plane.mode, Mode::Wireframe | Mode::TriangleDensity);
        for words in plane.words.chunks_exact(plane.mode.words() as usize) {
            if plane.mode == Mode::Overdraw {
                covered += usize::from(f32::from_bits(words[0]) > 0.);
                available += 1;
            } else {
                let tag = f32::from_bits(*words.last().expect("geometry receipt word width"));
                covered += usize::from(tag != -2.);
                missing += usize::from(tag == -1.);
                available += usize::from(match plane.mode {
                    Mode::TriangleDensity => VisibleSource::from_tag(tag).is_some()
                        && f32::from_bits(words[0]).is_finite()
                        && f32::from_bits(words[0]) > 0.,
                    Mode::VertexNormals => tag >= 0. && words[..3].iter().any(|&v| f32::from_bits(v) != 0.),
                    _ => tag >= 0.,
                });
                if depth_qualified {
                    match VisibleSource::from_tag(tag) {
                        Some(VisibleSource::StandardMaterial) => visible.standard_material += 1,
                        Some(VisibleSource::StreamedTerrain) => visible.streamed_terrain += 1,
                        Some(VisibleSource::ProceduralGrass) => visible.procedural_grass += 1,
                        None => continue,
                    }
                    wire_edges += usize::from(plane.mode == Mode::Wireframe && f32::from_bits(words[0]) > 0.);
                }
            }
        }
        receipt.covered_output_pixels = Some(covered);
        receipt.raster_hit_output_pixels = Some(covered);
        receipt.value_available_output_pixels = Some(available);
        receipt.missing_attribute_output_pixels = Some(missing);
        receipt.visible_output_pixels = depth_qualified.then_some(visible);
        receipt.wire_edge_output_pixels = (plane.mode == Mode::Wireframe).then_some(wire_edges);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widescreen_selected_preview_checks_owner_buffer_and_full_export_checks_all_words() {
        let limits = wgpu::Limits { max_storage_buffer_binding_size: 128 << 20, ..default() };
        let size = UVec2::new(4096, 2160);
        assert!(geometry_buffer_fits(Mode::VertexNormals, size, true, &limits));
        assert!(!geometry_buffer_fits(Mode::VertexNormals, size, false, &limits));
        let too_wide = UVec2::new(8192, 8192);
        assert!(!geometry_buffer_fits(Mode::VertexNormals, too_wide, true, &limits));
    }


    #[test]
    fn wire_interior_is_covered_and_unmeasured_pixels_have_no_producer() {
        let plane = Plane {
            mode: Mode::Wireframe,
            availability: Availability::READY,
            source_frame: Some(1),
            gi: None,
            terrain_source_availability: None,
            geometry: None,
            producer: None,
            words: [0.0_f32, 2.0, 1.0, 3.0, 0.0, -2.0]
                .map(f32::to_bits)
                .to_vec(),
        };
        assert!(matches!(sample(&plane, 0).value, Some(Value::Scalar(0.))));
        assert!(matches!(sample(&plane, 2).value, Some(Value::Scalar(1.))));
        assert_eq!(sample(&plane, 4).availability.status, Status::Uncovered);
    }

    #[test]
    fn vertex_color_distinguishes_a_missing_attribute_from_a_raster_miss() {
        let plane = Plane {
            mode: Mode::VertexColor, availability: Availability::READY, source_frame: Some(1),
            gi: None, terrain_source_availability: None, geometry: None, producer: None,
            words: [0_f32, 0., 0., 0., -1., 0., 0., 0., 0., -2.].map(f32::to_bits).to_vec(),
        };
        assert_eq!(sample(&plane, 0).availability.status, Status::MissingAttribute);
        assert_eq!(sample(&plane, 5).availability.status, Status::Uncovered);
    }

    #[test]
    fn zero_alpha_black_is_a_covered_raw_vertex_color() {
        let plane = Plane {
            mode: Mode::VertexColor,
            availability: Availability::READY,
            source_frame: Some(1),
            gi: None,
            terrain_source_availability: None,
            geometry: None,
            producer: None,
            words: [0.0_f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, -1.0]
                .map(f32::to_bits)
                .to_vec(),
        };
        let observed = sample(&plane, 0);
        assert!(matches!(
            observed.value,
            Some(Value::VertexColor([0., 0., 0., 0.]))
        ));
        assert_eq!(observed.availability.status, Status::Ready);
        assert_eq!(sample(&plane, 5).availability.status, Status::MissingAttribute);
    }
}
