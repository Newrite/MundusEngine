//! Demand-driven diagnostic views of one submitted main-eye frame.
mod capture;
mod deferred;
mod geometry;
mod geometry_timing;
mod gpu;
mod id_source;
mod overlay;
mod preview;
mod producers;
mod spatial;
pub(crate) mod ui;
mod world;
pub(crate) use gpu::install_unrelated_shader_probe;

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use bevy::{
    app::AppExit, core_pipeline::prepass::PlacementIdPrepass, prelude::*,
    render::render_resource::TextureUsages,
};
use serde::Serialize;

use super::MainEye;
use crate::{
    editor::records::GeometryPlacement,
    startup,
    stream::{PlacementPickContext, Stream, TERRAIN_PICK_TAG},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Mode {
    Final,
    Depth,
    Id,
    Ao,
    BaseColor,
    Roughness,
    Metallic,
    GeometricNormal,
    ShadingNormal,
    Direct,
    Indirect,
    GiCoverage,
    Shadow,
    Wireframe,
    Vertices,
    VertexNormals,
    VertexColor,
    TriangleDensity,
    Overdraw,
    MainLod,
    ShadowLod,
    ReflectionLod,
    ScreenReflectionSource,
    TerrainResidency,
}

#[derive(Serialize)]
struct ChannelContract {
    source: &'static str,
    applies_to: &'static str,
    zero_or_clear: &'static str,
    missing: &'static str,
}

impl Mode {
    const DEFAULT: [Self; 4] = [Self::Final, Self::Depth, Self::Id, Self::Ao];
    const SURFACE: [Self; 4] = [
        Self::BaseColor,
        Self::Roughness,
        Self::Metallic,
        Self::ShadingNormal,
    ];
    const LIGHTING: [Self; 4] = [Self::Direct, Self::Indirect, Self::GiCoverage, Self::Shadow];
    const GEOMETRY: [Self; 4] = [
        Self::Wireframe,
        Self::VertexColor,
        Self::TriangleDensity,
        Self::Overdraw,
    ];
    const WORLD: [Self; 4] = [
        Self::MainLod, Self::ShadowLod, Self::ReflectionLod, Self::TerrainResidency,
    ];
    const OPEN_WORLD: [Self; 5] = [
        Self::MainLod, Self::ShadowLod, Self::ReflectionLod, Self::ScreenReflectionSource,
        Self::TerrainResidency,
    ];
    pub(crate) const ALL: [Self; 24] = [
        Self::Final,
        Self::Depth,
        Self::Id,
        Self::Ao,
        Self::BaseColor,
        Self::Roughness,
        Self::Metallic,
        Self::GeometricNormal,
        Self::ShadingNormal,
        Self::Direct,
        Self::Indirect,
        Self::GiCoverage,
        Self::Shadow,
        Self::Wireframe,
        Self::Vertices,
        Self::VertexNormals,
        Self::VertexColor,
        Self::TriangleDensity,
        Self::Overdraw,
        Self::MainLod,
        Self::ShadowLod,
        Self::ReflectionLod,
        Self::ScreenReflectionSource,
        Self::TerrainResidency,
    ];

    fn world(self) -> bool {
        Self::OPEN_WORLD.contains(&self)
    }

    fn producer_image(self) -> bool {
        matches!(self, Self::ShadowLod | Self::ReflectionLod | Self::ScreenReflectionSource)
    }

    fn submission_table(self) -> bool {
        Self::WORLD.contains(&self)
    }

    fn spatial(self) -> bool {
        matches!(self, Self::MainLod | Self::TerrainResidency)
    }

    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Final => "final",
            Self::Depth => "depth",
            Self::Id => "id",
            Self::Ao => "ao",
            Self::BaseColor => "base-color",
            Self::Roughness => "roughness",
            Self::Metallic => "metallic",
            Self::GeometricNormal => "geometric-normal",
            Self::ShadingNormal => "shading-normal",
            Self::Direct => "direct",
            Self::Indirect => "indirect",
            Self::GiCoverage => "gi-coverage",
            Self::Shadow => "shadow",
            Self::Wireframe => "wireframe",
            Self::Vertices => "vertices",
            Self::VertexNormals => "vertex-normals",
            Self::VertexColor => "vertex-color",
            Self::TriangleDensity => "triangle-density",
            Self::Overdraw => "overdraw",
            Self::MainLod => "main-lod",
            Self::ShadowLod => "shadow-lod",
            Self::ReflectionLod => "reflection-lod",
            Self::ScreenReflectionSource => "screen-reflection-source",
            Self::TerrainResidency => "terrain-residency",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Final => "Final frame",
            Self::Depth => "Linear depth",
            Self::Id => "Instance ID",
            Self::Ao => "Ambient occlusion",
            Self::BaseColor => "Base color",
            Self::Roughness => "Perceptual roughness",
            Self::Metallic => "Metallic",
            Self::GeometricNormal => "Geometric normal (world)",
            Self::ShadingNormal => "Shading normal (world)",
            Self::Direct => "Direct surface light",
            Self::Indirect => "Indirect surface light",
            Self::GiCoverage => "Irradiance-volume coverage",
            Self::Shadow => "Directional shadow visibility",
            Self::Wireframe => "Wireframe",
            Self::Vertices => "Selected mesh vertices",
            Self::VertexNormals => "Selected vertex normals",
            Self::VertexColor => "Vertex color",
            Self::TriangleDensity => "Triangle density",
            Self::Overdraw => "Overdraw",
            Self::MainLod => "Main LOD and HLOD",
            Self::ShadowLod => "Directional caster LOD",
            Self::ReflectionLod => "Planar reflection geometry",
            Self::ScreenReflectionSource => "SSR main-eye donor",
            Self::TerrainResidency => "Terrain residency",
        }
    }

    fn contract(self) -> &'static ChannelContract {
        static CONTRACTS: std::sync::OnceLock<[ChannelContract; Mode::ALL.len()]> =
            std::sync::OnceLock::new();
        let contracts = CONTRACTS.get_or_init(|| {
            Mode::ALL.map(|mode| {
                include_str!("diagnostics/channels.md")
                    .lines()
                    .filter_map(|line| line.strip_prefix("| "))
                    .find_map(|line| {
                        let mut cells = line.split('|').map(str::trim);
                        (cells.next()? == mode.code()).then_some(())?;
                        Some(ChannelContract {
                            source: cells.next()?,
                            applies_to: cells.next()?,
                            zero_or_clear: cells.next()?,
                            missing: cells.next()?,
                        })
                    })
                    .expect("documented diagnostic channel")
            })
        });
        &contracts[self as usize]
    }

    fn units(self) -> &'static str {
        match self {
            Self::Final => "sRGB RGBA8",
            Self::Depth => "m",
            Self::Id => "uint32",
            Self::Ao => "visibility",
            Self::Shadow => "visibility fraction",
            Self::BaseColor => "linear RGB",
            Self::Roughness | Self::Metallic | Self::GiCoverage => "fraction",
            Self::GeometricNormal | Self::ShadingNormal => "world-space unit vector (X, Y, Z)",
            Self::Direct | Self::Indirect => "scene-linear RGB before exposure (renderer units)",
            Self::Wireframe => "edge (1) or interior (0)",
            Self::Vertices => "world-space position (m)",
            Self::VertexNormals => "world-space unit vector (X, Y, Z)",
            Self::VertexColor => "linear RGBA",
            Self::TriangleDensity => "px⁻² (main pass)",
            Self::Overdraw => "covered primitive samples per main-pass pixel",
            Self::MainLod => "submitted mesh rows",
            Self::ShadowLod => "light-space reverse-Z depth and submitted mesh rows",
            Self::ReflectionLod | Self::ScreenReflectionSource => "export RGB and source-view depth (m)",
            Self::TerrainResidency => "page allocations and submitted mesh rows",
        }
    }

    fn words(self) -> u64 {
        match self {
            Self::Id | Self::Ao | Self::Roughness | Self::Metallic | Self::GiCoverage => 2,
            Self::Shadow => 6,
            Self::BaseColor
            | Self::ShadingNormal
            | Self::GeometricNormal
            | Self::Direct
            | Self::Indirect
            | Self::Vertices
            | Self::VertexNormals
            | Self::ReflectionLod
            | Self::ScreenReflectionSource => 4,
            Self::VertexColor => 5,
            Self::Wireframe | Self::TriangleDensity => 2,
            _ => 1,
        }
    }

    fn has_main_pass_sample(self) -> bool {
        matches!(self, Self::Depth | Self::Id | Self::Ao)
            || self.deferred()
            || self.geometry().is_some()
    }

    fn terrain_surface(self) -> bool {
        matches!(self, Self::BaseColor | Self::ShadingNormal | Self::GeometricNormal)
    }

    fn deferred(self) -> bool {
        matches!(
            self,
            Self::BaseColor
                | Self::Roughness
                | Self::Metallic
                | Self::GeometricNormal
                | Self::ShadingNormal
                | Self::Direct
                | Self::Indirect
                | Self::GiCoverage
                | Self::Shadow
        )
    }

    fn slot(self) -> Option<usize> {
        match self {
            Self::BaseColor => Some(0),
            Self::Roughness => Some(1),
            Self::Metallic => Some(2),
            Self::ShadingNormal => Some(3),
            Self::Direct => Some(4),
            Self::Indirect => Some(5),
            Self::GiCoverage => Some(6),
            Self::Shadow => Some(7),
            _ => None,
        }
    }

    fn geometry(self) -> Option<bevy_pbr::GeometryDiagnostic> {
        use bevy_pbr::GeometryDiagnostic as GpuMode;
        Some(match self {
            Self::Wireframe => GpuMode::Wireframe,
            Self::Vertices => GpuMode::Vertices,
            Self::VertexNormals => GpuMode::VertexNormals,
            Self::VertexColor => GpuMode::VertexColor,
            Self::TriangleDensity => GpuMode::TriangleDensity,
            Self::Overdraw => GpuMode::Overdraw,
            _ => return None,
        })
    }

    fn display_encoding(self) -> &'static str {
        match self {
            Self::Final | Self::BaseColor => "sRGB",
            Self::Depth => "grayscale, near white and far black",
            Self::Id => "categorical color",
            Self::Ao => "linear grayscale on opaque depth, checkerboard on clear depth",
            Self::Roughness | Self::Metallic | Self::GiCoverage | Self::Shadow => {
                "linear grayscale"
            }
            Self::GeometricNormal | Self::ShadingNormal => "RGB = 0.5 + 0.5 * (X, Y, Z)",
            Self::Direct | Self::Indirect => {
                "sRGB of x/(1+x), where x is raw RGB times camera exposure"
            }
            Self::Wireframe => "white edge within one main-pass pixel, black covered interior",
            Self::Vertices => "amber vertex points",
            Self::VertexNormals => "RGB = 0.5 + 0.5 * (X, Y, Z)",
            Self::VertexColor => "sRGB of the RGB components, raw alpha in controls",
            Self::TriangleDensity => "linear grayscale of log2(1 + 65536 * density), white at range maximum",
            Self::Overdraw => "linear grayscale of log2(1 + count), white at range maximum",
            Self::MainLod => "colored submitted group bounds over neutral scene",
            Self::TerrainResidency => "colored streamed page bounds over neutral scene",
            Self::ShadowLod => "light-space reverse-Z grayscale, checkerboard for clear depth",
            Self::ReflectionLod | Self::ScreenReflectionSource => "sRGB of export RGB/(1+RGB), checkerboard for clear depth",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DepthRange {
    near: f32,
    far: f32,
}

impl DepthRange {
    pub(crate) const PRESETS: [Self; 6] = [
        Self { near: 0., far: 10. },
        Self { near: 0., far: 50. },
        Self {
            near: 0.,
            far: 250.,
        },
        Self { near: 0., far: 1000. },
        Self { near: 0., far: 2500. },
        Self { near: 0., far: 10000. },
    ];

    pub(crate) fn new(near: f32, far: f32) -> Result<Self, &'static str> {
        (near.is_finite() && far.is_finite() && near >= 0. && far > near)
            .then_some(Self { near, far })
            .ok_or("depth visualization range must be finite and satisfy 0 <= MIN < MAX")
    }

    pub(crate) fn label(self) -> String {
        format!("{}–{} m", self.near, self.far)
    }

    fn unit(self, metres: f32) -> f32 {
        ((metres - self.near) / (self.far - self.near)).clamp(0., 1.)
    }
}

impl Default for DepthRange {
    fn default() -> Self {
        Self::PRESETS[1]
    }
}

#[derive(Clone, Copy, PartialEq)]
struct DisplayRanges {
    depth: DepthRange,
    density_max: f32,
    overdraw_max: u32,
}

impl Default for DisplayRanges {
    fn default() -> Self {
        Self {
            depth: DepthRange::default(),
            density_max: 4095. / 65536.,
            overdraw_max: 31,
        }
    }
}

impl DisplayRanges {
    fn endpoints(self, mode: Mode) -> Option<[f32; 2]> {
        match mode {
            Mode::Depth => Some([self.depth.near, self.depth.far]),
            Mode::TriangleDensity => Some([0., self.density_max]),
            Mode::Overdraw => Some([0., self.overdraw_max as f32]),
            _ => None,
        }
    }

    fn density_limit_label(limit: f64) -> String {
        format!("{limit:.4e}")
    }

    fn label(self, mode: Mode) -> Option<String> {
        match mode {
            Mode::Depth => Some(format!("{} · near white, far black", self.depth.label())),
            Mode::TriangleDensity => Some(format!(
                "0–{} px⁻² · log, white at limit",
                Self::density_limit_label(f64::from(self.density_max))
            )),
            Mode::Overdraw => Some(format!("0–{} layers/pixel · log, white at limit", self.overdraw_max)),
            _ => None,
        }
    }

    fn clamps(self, mode: Mode, value: Value) -> bool {
        match (mode, value) {
            (Mode::Depth, Value::Scalar(depth)) => depth <= self.depth.near || depth >= self.depth.far,
            (Mode::TriangleDensity, Value::Scalar(density)) => density >= self.density_max,
            (Mode::Overdraw, Value::Count(layers)) => layers >= self.overdraw_max,
            _ => false,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Launch {
    pub(crate) output: Option<PathBuf>,
    pub(crate) runtime: Option<PathBuf>,
    pub(crate) modes: Option<Vec<Mode>>,
    pub(crate) depth_range: DepthRange,
    pub(crate) pixels: Vec<UVec2>,
    pub(crate) placement: Option<mundus_records::PlacementKey>,
    pub(crate) timing: bool,
    pub(crate) shadow_layer: Option<u32>,
}

impl Launch {
    pub(crate) fn requested(&self) -> bool {
        self.output.is_some() || self.runtime.is_some()
    }

    pub(crate) fn parse_modes(&mut self, value: &str) -> Result<(), String> {
        let mut modes = Vec::new();
        for code in value.split(',') {
            let mode = Mode::ALL
                .into_iter()
                .find(|mode| mode.code() == code)
                .ok_or_else(|| format!("unknown render diagnostic mode {code:?}"))?;
            if !modes.contains(&mode) {
                modes.push(mode);
            }
        }
        self.modes = Some(modes);
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.output.is_some() && self.runtime.is_some() {
            return Err("choose --render-debug or --render-debug-runtime");
        }
        if !self.requested()
            && (self.modes.is_some()
                || self.depth_range != DepthRange::default()
                || !self.pixels.is_empty()
                || self.placement.is_some()
                || self.timing
                || self.shadow_layer.is_some())
        {
            return Err(
                "render diagnostic options require --render-debug or --render-debug-runtime",
            );
        }
        if self.shadow_layer.is_some() && !self.modes().contains(&Mode::ShadowLod) {
            return Err("--render-debug-shadow-layer requires shadow-lod");
        }
        if self.placement.is_some()
            && !self
                .modes()
                .iter()
                .any(|mode| mode.geometry().is_some_and(|mode| mode.selected()))
        {
            return Err("--render-debug-placement requires vertices or vertex-normals");
        }
        Ok(())
    }

    pub(crate) fn wants_id(&self) -> bool {
        self.requested()
            && self
                .modes
                .as_deref()
                .is_none_or(|modes| modes.contains(&Mode::Id))
    }

    fn modes(&self) -> &[Mode] {
        self.modes.as_deref().unwrap_or(&Mode::DEFAULT)
    }
}

#[derive(Clone)]
struct Request {
    id: u64,
    modes: Vec<Mode>,
    preview: Option<preview::Request>,
    shadow: Option<producers::ShadowChoice>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Ready,
    Disabled,
    Pending,
    Unsupported,
    Uncovered,
    MissingAttribute,
    Failed,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Disabled => "Disabled",
            Self::Pending => "Pending",
            Self::Unsupported => "Unsupported",
            Self::Uncovered => "Uncovered",
            Self::MissingAttribute => "Missing attribute",
            Self::Failed => "Failed",
        }
    }
}

#[derive(Clone, Copy, Serialize)]
struct Availability {
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

impl Availability {
    const READY: Self = Self::new(Status::Ready, None);

    const fn new(status: Status, reason: Option<&'static str>) -> Self {
        Self { status, reason }
    }

    const fn pending(reason: &'static str) -> Self {
        Self::new(Status::Pending, Some(reason))
    }

    const fn unsupported(reason: &'static str) -> Self {
        Self::new(Status::Unsupported, Some(reason))
    }
}

struct Plane {
    mode: Mode,
    availability: Availability,
    source_frame: Option<u32>,
    gi: Option<deferred::GiReceipt>,
    terrain_source_availability: Option<Availability>,
    geometry: Option<geometry::Receipt>,
    producer: Option<producers::Receipt>,
    words: Vec<u32>,
}

#[derive(Serialize)]
struct CameraAtFrame {
    name: &'static str,
    entity: u64,
    space: String,
    world_from_view: [[f32; 4]; 4],
    clip_from_view: [[f32; 4]; 4],
    target_size: [u32; 2],
    viewport_origin: [u32; 2],
    viewport_size: [u32; 2],
    main_pass_size: [u32; 2],
    exposure: f32,
}

struct Frame {
    request: u64,
    frame: u32,
    camera: CameraAtFrame,
    placement: Option<PlacementPickContext>,
    selected_placement: Option<GeometryPlacement<'static>>,
    planes: Vec<Plane>,
    timing: Option<serde_json::Value>,
    world: Option<world::Report>,
    preview: Option<preview::Request>,
}

impl Frame {
    fn size(&self) -> UVec2 {
        UVec2::from_array(self.camera.viewport_size)
    }

    fn plane(&self, mode: Mode) -> Option<&Plane> {
        self.planes.iter().find(|plane| plane.mode == mode)
    }

    fn is_current_main_eye(&self, plane: &Plane) -> bool {
        self.camera.name == "MainEye"
            && plane.availability.status == Status::Ready
            && plane.producer.is_none()
            && plane.source_frame == Some(self.frame)
            && !plane.mode.producer_image()
    }

    fn sample(&self, plane: &Plane, pixel: UVec2) -> Sample {
        if plane.availability.status != Status::Ready {
            return Sample::empty(plane.availability);
        }
        if plane.mode.world() && !plane.mode.producer_image() {
            return Sample::empty(Availability::new(Status::Uncovered, Some("submission table has no pixel sample")));
        }
        let size = self.size();
        if !pixel.cmplt(size).all() {
            return Sample::empty(Availability::new(
                Status::Uncovered,
                Some("outside viewport"),
            ));
        }
        let index = if let Some(preview) = &self.preview {
            let at = preview.pixel.map(|anchor| geometry::marker_source(self, plane, anchor));
            if at != Some(pixel) || plane.words.is_empty() {
                return Sample::empty(Availability::new(
                    Status::Uncovered,
                    Some("pixel was not probed in this frame"),
                ));
            }
            0
        } else {
            ((u64::from(pixel.y) * u64::from(size.x) + u64::from(pixel.x)) * plane.mode.words())
                as usize
        };
        let value = plane.words[index];
        match plane.mode {
            Mode::Final => Sample::new(Value::Color(value.to_le_bytes())),
            Mode::Depth if value == 0 => Sample::new(Value::Scalar(0.))
                .with_availability(Status::Uncovered, "opaque depth clear"),
            Mode::Depth => Sample::new(Value::Scalar(f32::from_bits(value))),
            Mode::Ao => {
                let sample = Sample::new(Value::Scalar(f32::from_bits(value)));
                if plane.words[index + 1] == 0 {
                    sample.with_source("screen_space_ambient_visibility")
                } else {
                    sample.with_source("clear_depth_resolve")
                        .with_availability(Status::Uncovered, "clear-depth AO resolve without an opaque surface")
                }
            }
            Mode::ShadowLod | Mode::ReflectionLod | Mode::ScreenReflectionSource => {
                producers::sample(plane, index)
            }
            Mode::Id => {
                let sample = Sample::new(Value::Id(value));
                let (class, reason) = match plane.words[index + 1] {
                    1 if value == TERRAIN_PICK_TAG => ("terrain", None),
                    1 => ("placement", None),
                    2 => ("ambiguous_portal", Some("source placement and portal share depth inside the aperture")),
                    3 => ("untagged_surface", Some("visible opaque surface has no authoring ID")),
                    4 => ("different_prepass_surface", Some("placement tag belongs to a different prepass depth")),
                    _ => ("clear_depth", Some("opaque depth clear")),
                };
                let sample = sample.with_source(class);
                if let Some(reason) = reason {
                    sample.with_availability(Status::Uncovered, reason)
                } else {
                    sample
                }
            }
            mode if mode.geometry().is_some() => geometry::sample(plane, index),
            mode => deferred::sample(mode, &plane.words[index..][..mode.words() as usize]),
        }
    }

    fn placement_key(&self, stream: &Stream, pixel: UVec2) -> Option<String> {
        let plane = self.plane(Mode::Id)?;
        let sample = self.sample(plane, pixel);
        let Value::Id(tag) = sample
            .value
            .filter(|_| sample.availability.status == Status::Ready)?
        else {
            return None;
        };
        let space = &self.camera.space;
        let hit = stream.editor_pick_placement(space, self.placement?, tag)?;
        let (key, _) = hit.identity?;
        Some(key.to_string())
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(untagged)]
enum Value {
    Color([u8; 4]),
    Scalar(f32),
    Id(u32),
    Vector([f32; 3]),
    Shadow(deferred::ShadowSample),
    VertexColor([f32; 4]),
    Count(u32),
    Reflection(producers::ReflectionSample),
}

#[derive(Clone, Copy, Serialize)]
struct Sample {
    #[serde(flatten)]
    availability: Availability,
    value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'static str>,
}

impl Sample {
    fn empty(availability: Availability) -> Self {
        Self {
            availability,
            value: None,
            source: None,
        }
    }

    fn new(value: Value) -> Self {
        Self {
            availability: Availability::READY,
            value: Some(value),
            source: None,
        }
    }

    fn with_source(mut self, source: &'static str) -> Self {
        self.source = Some(source);
        self
    }

    fn with_availability(mut self, status: Status, reason: &'static str) -> Self {
        self.availability = Availability::new(status, Some(reason));
        self
    }
}

#[derive(Resource)]
pub(crate) struct Diagnostics {
    request: Option<Request>,
    latest: Option<Frame>,
    preview_request: Option<Request>,
    preview_frame: Option<Frame>,
    active_preview: Option<preview::Active>,
    presented_previews: Vec<preview::Presented>,
    saved: Option<Result<PathBuf, String>>,
    sequence: u64,
    editor_output: Option<PathBuf>,
    launch: Launch,
    job: Option<CaptureJob>,
    runtime_ids: bool,
    completed: bool,
    selecting_placement: bool,
}

#[derive(Clone, Copy)]
struct Probe {
    mode: Mode,
    pixel: UVec2,
}

#[derive(Clone, Copy, Serialize)]
struct ProducerProbe {
    plane: producers::ProbePlane,
    texel: [u32; 2],
    source_render_frame: u32,
}

impl ProducerProbe {
    fn at(frame: &Frame, plane: &Plane, pixel: UVec2) -> Option<Self> {
        (plane.availability.status == Status::Ready).then_some(())?;
        let source = plane.producer?;
        Some(Self {
            plane: source.probe_plane(),
            texel: producers::texel(pixel, frame.size(), source.size())?.to_array(),
            source_render_frame: plane.source_frame?,
        })
    }

    fn matches(self, other: Self) -> bool {
        self.plane == other.plane && self.texel == other.texel
    }
}

#[derive(Clone, Copy)]
struct EditorProbe {
    point: Probe,
    pinned: bool,
    displayed_frame: Option<u32>,
    producer: Option<ProducerProbe>,
}

struct EditorCapture {
    viewport: preview::Viewport,
    space: String,
    selected_placement: Option<GeometryPlacement<'static>>,
    probe: Option<EditorProbe>,
}

impl EditorCapture {
    fn validate(&self, frame: &Frame) -> Result<(), &'static str> {
        if !self.viewport.matches_frame(&frame.camera) || self.space != frame.camera.space {
            return Err("camera, viewport or space changed before capture");
        }
        if self.selected_placement != frame.selected_placement {
            return Err("selected placement changed before the point raster was captured");
        }
        Ok(())
    }
}

enum CaptureControls {
    Exact(Vec<UVec2>),
    Editor(EditorCapture),
}

const CAPTURE_RECHECK: Duration = Duration::from_millis(100);

struct CaptureJob {
    request: u64,
    deadline: Instant,
    retry_at: Option<Instant>,
    output: PathBuf,
    ranges: DisplayRanges,
    controls: CaptureControls,
    modes: Vec<Mode>,
    shadow: Option<producers::ShadowChoice>,
    exit: bool,
}

impl CaptureJob {
    fn retry_due(&mut self, now: Instant) -> bool {
        now >= *self.retry_at.get_or_insert(now + CAPTURE_RECHECK)
    }
}

impl Diagnostics {
    #[cfg(test)]
    fn test() -> Self {
        Self {
            request: None,
            latest: None,
            preview_request: None,
            preview_frame: None,
            active_preview: None,
            presented_previews: Vec::new(),
            saved: None,
            sequence: 0,
            editor_output: None,
            launch: Launch::default(),
            job: None,
            runtime_ids: false,
            completed: false,
            selecting_placement: false,
        }
    }


    fn submit(&mut self, modes: Vec<Mode>, shadow: Option<producers::ShadowChoice>) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        let id = self.sequence;
        self.request = Some(Request {
            id,
            modes,
            preview: None,
            shadow,
        });
        id
    }

    fn submit_preview(&mut self, modes: Vec<Mode>, preview: preview::Request) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        let id = self.sequence;
        self.preview_request = Some(Request {
            id,
            modes,
            shadow: preview.shadow.map(producers::ShadowChoice::Exact),
            preview: Some(preview),
        });
        id
    }

    fn cancel_preview(&mut self) {
        self.preview_request = None;
        self.preview_frame = None;
    }

    fn next_request(&self) -> Option<&Request> {
        self.request.as_ref().or(self.preview_request.as_ref())
    }

    fn attachment_modes(&self) -> impl Iterator<Item = Mode> {
        // A Pending capture releases render work during its backoff, while its
        // camera attachments stay resident for the next eligible request.
        self.active_preview
            .iter()
            .flat_map(|active| active.outputs.iter().map(|(mode, _)| *mode))
            .chain(self.job
            .iter()
            .map(|job| job.modes.as_slice())
            .chain(self.next_request().map(|request| request.modes.as_slice()))
            .flatten()
            .copied())
    }

    pub(crate) fn start_workbench_witness(
        &mut self,
        output: PathBuf,
        codes: &str,
        pixels: Vec<UVec2>,
    ) -> Result<u64, String> {
        if self.job.is_some() {
            return Err("A diagnostic capture is already in progress".into());
        }
        let mut launch = Launch::default();
        launch.parse_modes(codes)?;
        self.start_capture(
            output,
            launch.modes().to_vec(),
            DisplayRanges::default(),
            CaptureControls::Exact(pixels),
            None,
            false,
        );
        Ok(self.sequence)
    }

    pub(crate) fn workbench_witness(&mut self) -> Option<Result<PathBuf, String>> {
        self.saved.take()
    }

    fn start_capture(
        &mut self,
        output: PathBuf,
        modes: Vec<Mode>,
        ranges: DisplayRanges,
        controls: CaptureControls,
        shadow: Option<producers::ShadowChoice>,
        exit: bool,
    ) {
        let request = self.submit(modes.clone(), shadow);
        self.saved = None;
        self.job = Some(CaptureJob {
            request,
            deadline: Instant::now() + Duration::from_secs(8),
            retry_at: None,
            output,
            ranges,
            controls,
            modes,
            shadow,
            exit,
        });
    }
}

pub(crate) fn install(app: &mut App, launch: Launch, editor_output: Option<PathBuf>) {
    if !launch.requested() && editor_output.is_none() {
        return;
    }
    let runtime_ids = editor_output.is_none() && launch.wants_id();
    if runtime_ids
        && !app
            .world()
            .contains_resource::<super::viewport_depth::PlacementPicking>()
    {
        bevy::pbr::install_static_mesh_row_tags(app);
    }
    let timing = launch.timing;
    app.insert_resource(Diagnostics {
        request: None,
        latest: None,
        preview_request: None,
        preview_frame: None,
        active_preview: None,
        presented_previews: Vec::new(),
        saved: None,
        sequence: 0,
        editor_output,
        launch,
        job: None,
        runtime_ids,
        completed: false,
        selecting_placement: false,
    });
    app.sub_app_mut(bevy::render::RenderApp)
        .insert_resource(bevy::render::mesh::TrackDiagnosticPositionBounds);
    gpu::install(app, timing);
    app.add_systems(
        PostUpdate,
        drive
            .after(bevy::camera::CameraUpdateSystems)
            .after(bevy_egui::EguiPostUpdateSet::ProcessOutput)
            .run_if(startup::gameplay),
    );
}

#[derive(Component)]
struct DiagnosticAttachments {
    original_depth_usage: TextureUsages,
    added_placement_prepass: bool,
}

fn drive(
    mut commands: Commands,
    mut diagnostics: ResMut<Diagnostics>,
    mut cameras: Query<
        (
            Entity,
            &mut Camera3d,
            Has<PlacementIdPrepass>,
            Option<&DiagnosticAttachments>,
        ),
        With<MainEye>,
    >,
    pilot: Res<crate::Pilot>,
    stream: Res<Stream>,
    keys: Res<ButtonInput<KeyCode>>,
    view_output: Res<crate::main_view::MainViewOutput>,
    mut workspace: Option<ResMut<crate::editor::records::Workspace>>,
    mut exit: MessageWriter<AppExit>,
) {
    if diagnostics.job.is_none() && !diagnostics.completed {
        let automatic = diagnostics.launch.output.as_ref();
        let runtime = diagnostics.launch.runtime.as_ref();
        let offscreen = matches!(*view_output, crate::main_view::MainViewOutput::Image { .. });
        let capture = automatic.cloned().map(|path| (path, true)).or_else(|| {
            runtime
                .filter(|_| offscreen || keys.just_pressed(KeyCode::F9))
                .cloned()
                .map(|path| (path, offscreen))
        });
        if let Some((path, exit)) = capture
            && stream.ready(&pilot.space)
        {
            if !diagnostics.selecting_placement
                && let Some(key) = diagnostics.launch.placement.clone()
                && let Some(workspace) = workspace.as_deref_mut()
            {
                workspace.select_diagnostic_placement(key);
                diagnostics.selecting_placement = true;
            }
            let modes = diagnostics.launch.modes().to_vec();
            let depth_range = diagnostics.launch.depth_range;
            let pixels = diagnostics.launch.pixels.clone();
            let shadow = diagnostics
                .launch
                .shadow_layer
                .map(producers::ShadowChoice::Layer);
            diagnostics.start_capture(
                path,
                modes,
                DisplayRanges { depth: depth_range, ..default() },
                CaptureControls::Exact(pixels),
                shadow,
                exit,
            );
        }
    }
    if let Some(mut job) = diagnostics.job.take() {
        let frame = diagnostics
            .latest
            .as_ref()
            .filter(|frame| frame.request == job.request);
        let now = Instant::now();
        let expired = now >= job.deadline;
        if let Some(frame) = frame {
            let pending = frame
                .planes
                .iter()
                .any(|plane| plane.availability.status == Status::Pending);
            let matches_capture = match &job.controls {
                CaptureControls::Exact(_) => true,
                CaptureControls::Editor(capture) => capture.validate(frame).is_ok(),
            };
            if pending && !expired && matches_capture {
                if job.retry_due(now) {
                    job.request = diagnostics.submit(job.modes.clone(), job.shadow);
                    job.retry_at = None;
                    diagnostics.latest = None;
                }
                diagnostics.job = Some(job);
            } else {
                let render_frame = frame.frame;
                let output = capture::write(&job, frame, &stream);
                diagnostics.completed |= job.exit;
                diagnostics.latest = None;
                match output {
                    Ok(path) => {
                        info!(path = %path.display(), render_frame, "render diagnostic capture saved");
                        if diagnostics.editor_output.is_some() {
                            diagnostics.saved = Some(Ok(path));
                        }
                        if job.exit {
                            exit.write(AppExit::Success);
                        }
                    }
                    Err(error) => {
                        error!(%error, path = %job.output.display(), "render diagnostic capture failed");
                        if diagnostics.editor_output.is_some() {
                            diagnostics.saved = Some(Err(error.to_string()));
                        }
                        if job.exit {
                            exit.write(AppExit::error());
                        }
                    }
                }
            }
        } else if expired {
            diagnostics.request = None;
            let reason = "main eye did not complete the render diagnostic request";
            error!("{reason}");
            if diagnostics.editor_output.is_some() {
                diagnostics.saved = Some(Err(reason.to_owned()));
            }
            if job.exit {
                exit.write(AppExit::error());
            }
        } else {
            diagnostics.job = Some(job);
        }
    }

    if let Ok((entity, mut camera, placement_prepass, original)) = cameras.single_mut() {
        let needs_id = diagnostics.runtime_ids && diagnostics.attachment_modes().any(|mode| mode == Mode::Id);
        let needs_depth = needs_id
            || diagnostics
                .attachment_modes()
                .any(|mode| matches!(mode, Mode::Depth | Mode::Ao) || mode.deferred());
        let current = TextureUsages::from(camera.depth_texture_usages);
        if needs_depth
            && original.is_none()
            && (!current.contains(TextureUsages::TEXTURE_BINDING)
                || (needs_id && !placement_prepass))
        {
            commands.entity(entity).insert(DiagnosticAttachments {
                original_depth_usage: current,
                added_placement_prepass: needs_id && !placement_prepass,
            });
            if !current.contains(TextureUsages::TEXTURE_BINDING) {
                camera.depth_texture_usages = (current | TextureUsages::TEXTURE_BINDING).into();
            }
            if needs_id && !placement_prepass {
                commands.entity(entity).insert(PlacementIdPrepass);
            }
        } else if !needs_depth && let Some(original) = original {
            camera.depth_texture_usages = original.original_depth_usage.into();
            commands.entity(entity).remove::<DiagnosticAttachments>();
            if original.added_placement_prepass {
                commands.entity(entity).remove::<PlacementIdPrepass>();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_capture_keeps_camera_attachment_demand_between_requests() {
        let mut diagnostics = Diagnostics::test();
        diagnostics.start_capture(
            PathBuf::new(),
            vec![Mode::Id, Mode::Depth],
            DisplayRanges::default(),
            CaptureControls::Exact(Vec::new()),
            None,
            false,
        );

        diagnostics.request = None;
        assert!(diagnostics.next_request().is_none());
        assert_eq!(diagnostics.attachment_modes().collect::<Vec<_>>(), [Mode::Id, Mode::Depth]);
        diagnostics.job = None;
        assert_eq!(diagnostics.attachment_modes().next(), None);
    }

    #[test]
    fn capture_recheck_is_paced_after_a_pending_frame() {
        let start = Instant::now();
        let mut job = CaptureJob {
            request: 1,
            deadline: start + Duration::from_secs(8),
            retry_at: None,
            output: PathBuf::new(),
            ranges: DisplayRanges::default(),
            controls: CaptureControls::Exact(Vec::new()),
            modes: vec![Mode::Final],
            shadow: None,
            exit: false,
        };
        assert!(!job.retry_due(start));
        assert!(!job.retry_due(start + CAPTURE_RECHECK / 2));
        assert!(job.retry_due(start + CAPTURE_RECHECK));
    }

    #[test]
    fn diagnostic_density_limit_label_keeps_the_smallest_editable_value_visible() {
        let limits = DisplayRanges { density_max: 0.000001, ..default() };
        assert_eq!(
            limits.label(Mode::TriangleDensity).as_deref(),
            Some("0–1.0000e-6 px⁻² · log, white at limit"),
        );
    }

    #[test]
    fn all_modes_have_a_complete_channel_contract() {
        assert_eq!(Mode::ALL.len(), 24);
        for (index, mode) in Mode::ALL.into_iter().enumerate() {
            assert_eq!(mode as usize, index);
            let contract = mode.contract();
            assert!([contract.source, contract.applies_to, contract.zero_or_clear, contract.missing]
                .iter().all(|cell| !cell.is_empty()));
        }
    }

    #[test]
    fn diagnostic_depth_range_is_metric_and_does_not_change_raw_value() {
        let range = DepthRange::new(1., 9.).unwrap();
        assert_eq!(range.unit(1.), 0.);
        assert_eq!(range.unit(5.), 0.5);
        assert_eq!(range.unit(90.), 1.);
        assert!(DepthRange::new(1., 1.).is_err());
        assert!(DepthRange::new(0., f32::INFINITY).is_err());
    }
}
