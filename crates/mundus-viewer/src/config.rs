pub(crate) mod forest_lod;
pub(crate) mod lighting;
pub(crate) mod quality;
pub(crate) mod texture_retention;

use bevy::{
    camera::{Exposure, PerspectiveProjection},
    prelude::Resource,
    window::{PresentMode, WindowResolution},
};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor, value::MapAccessDeserializer},
};
use std::{
    collections::BTreeMap,
    error::Error,
    fmt, fs, io,
    marker::PhantomData,
    num::{NonZeroU32, NonZeroU64},
    path::Path,
    time::Duration,
};

use crate::residency::Budgets;
use lighting::LightingSettings;

pub(crate) const DEFAULT_STATIC_MESH_BATCH_CELL_METERS: NonZeroU32 = NonZeroU32::new(128).unwrap();
pub(crate) const DEFAULT_MESH_SCHEDULE_BUDGET_US: NonZeroU64 = NonZeroU64::new(1_000).unwrap();
pub(crate) const DEFAULT_PLACEMENT_PAGE_APPLY_BUDGET_US: NonZeroU64 = NonZeroU64::new(500).unwrap();
pub(crate) const DEFAULT_PLACEMENT_PAGE_READ_BYTES: NonZeroU64 =
    NonZeroU64::new(4 * 1024 * 1024).unwrap();
pub(crate) const DEFAULT_PLACEMENT_PAGE_JOBS: usize = 8;
const MAX_PLACEMENT_PAGE_JOBS: usize = 32;
pub(crate) const DEFAULT_TERRAIN_DETAIL_RADIUS_METERS: f32 = 6.5;
pub(crate) const DEFAULT_TERRAIN_RESIDENCY_BUDGET_US: NonZeroU64 = NonZeroU64::new(1_000).unwrap();
pub(crate) const DEFAULT_TERRAIN_OVERVIEW_STALL_TIMEOUT_MS: NonZeroU64 =
    NonZeroU64::new(200).unwrap();
pub(crate) const DEFAULT_TERRAIN_EDIT_CAPTURE_BUDGET_US: NonZeroU64 =
    NonZeroU64::new(1_000).unwrap();
const MAX_TERRAIN_COARSE_JOBS: usize = 4;

type Resolution = [NonZeroU32; 2];

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AtmosphereDiffuseFilter {
    #[default]
    Cosine,
    Sh2,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Overrides {
    #[serde(deserialize_with = "optional_object")]
    memory: Option<crate::memory::Settings>,
    #[serde(deserialize_with = "optional_object")]
    lighting: Option<LightingSettings>,
    #[serde(deserialize_with = "optional_object")]
    ray_irradiance: Option<crate::rtgi::Settings>,
    #[serde(deserialize_with = "specified")]
    dlaa: Option<bool>,
    #[serde(deserialize_with = "specified")]
    atmosphere_environment_reuse: Option<bool>,
    #[serde(deserialize_with = "specified")]
    atmosphere_lut_reuse: Option<bool>,
    #[serde(deserialize_with = "specified")]
    atmosphere_stable_aerial_rays: Option<bool>,
    #[serde(deserialize_with = "specified")]
    atmosphere_diffuse_filter: Option<AtmosphereDiffuseFilter>,
    #[serde(deserialize_with = "object")]
    pub texture: ReadOverrides,
    #[serde(deserialize_with = "specified")]
    pub texture_read_ahead: Option<bool>,
    #[serde(deserialize_with = "optional_object")]
    texture_retention: Option<texture_retention::TextureRetention>,
    #[serde(deserialize_with = "specified")]
    pub static_mesh_batch: Option<bool>,
    #[serde(deserialize_with = "specified")]
    static_mesh_batch_cell_meters: Option<NonZeroU32>,
    #[serde(deserialize_with = "specified")]
    static_mesh_batch_spatial_lod: Option<bool>,
    #[serde(deserialize_with = "specified")]
    main_spatial_middle_lod: Option<bool>,
    #[serde(deserialize_with = "specified")]
    main_spatial_visual_projection: Option<bool>,
    #[serde(deserialize_with = "specified")]
    coarse_visual_retention: Option<crate::forest_tier_startup::visual::CoarseRetentionMode>,
    #[serde(deserialize_with = "optional_object")]
    main_forest_distance_lod: Option<MainForestDistanceLod>,
    #[serde(deserialize_with = "optional_object")]
    main_forest_regional_lod: Option<forest_lod::RegionalLodOverrides>,
    static_mesh_batch_deferred: Option<bool>,
    #[serde(deserialize_with = "specified")]
    mesh_schedule_budget_us: Option<NonZeroU64>,
    #[serde(deserialize_with = "specified")]
    placement_page_apply_budget_us: Option<NonZeroU64>,
    #[serde(deserialize_with = "specified")]
    placement_page_read_bytes: Option<NonZeroU64>,
    #[serde(deserialize_with = "specified")]
    placement_page_jobs: Option<usize>,
    #[serde(deserialize_with = "object")]
    pub mesh: ReadOverrides,
    #[serde(deserialize_with = "object")]
    pub skin: SkinOverrides,
    #[serde(deserialize_with = "object")]
    pub terrain: BudgetOverrides,
    #[serde(deserialize_with = "specified")]
    terrain_coarse_jobs: Option<usize>,
    #[serde(deserialize_with = "specified")]
    terrain_publish_before_motion: Option<bool>,
    #[serde(deserialize_with = "specified")]
    terrain_detail_radius_meters: Option<f32>,
    #[serde(deserialize_with = "specified")]
    terrain_edit_capture_budget_us: Option<NonZeroU64>,
    #[serde(deserialize_with = "specified")]
    terrain_residency_budget_us: Option<NonZeroU64>,
    #[serde(deserialize_with = "specified")]
    terrain_overview_stall_timeout_ms: Option<NonZeroU64>,
    #[serde(deserialize_with = "object")]
    pub terrain_overview: BudgetOverrides,
    #[serde(deserialize_with = "object")]
    pub window: WindowOverrides,
    #[serde(deserialize_with = "specified")]
    camera_far_meters: Option<f32>,
    #[serde(deserialize_with = "optional_object")]
    exterior_atmosphere: Option<ExteriorAtmosphere>,
    #[serde(deserialize_with = "optional_object")]
    exterior_water: Option<ExteriorWater>,
    #[serde(deserialize_with = "optional_object")]
    exterior_shadows: Option<ExteriorShadows>,
    #[serde(deserialize_with = "optional_object")]
    local_spot_shadows: Option<LocalSpotShadows>,
    #[serde(deserialize_with = "specified")]
    static_shadow_lod: Option<StaticShadowLod>,
    #[serde(deserialize_with = "object")]
    terrain_colors: BTreeMap<u16, [f32; 3]>,
    #[serde(deserialize_with = "optional_object")]
    terrain_grass: Option<TerrainGrass>,
    #[serde(deserialize_with = "specified")]
    pub load_delay_ms: Option<u64>,
    #[serde(deserialize_with = "object")]
    pub profiling: ProfilingOverrides,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReadOverrides {
    #[serde(deserialize_with = "specified")]
    pub read_bytes: Option<u64>,
}

impl ReadOverrides {
    fn resolve(self, file: Self) -> Budgets {
        // Managed streams take their GPU allowance from their shared account.
        let defaults = Budgets::default();
        Budgets {
            read_bytes: self
                .read_bytes
                .or(file.read_bytes)
                .unwrap_or(defaults.read_bytes),
            ..defaults
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetOverrides {
    #[serde(deserialize_with = "specified")]
    pub gpu_bytes: Option<u64>,
    #[serde(deserialize_with = "specified")]
    pub read_bytes: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkinOverrides {
    #[serde(deserialize_with = "specified")]
    pose_bytes: Option<u64>,
    #[serde(deserialize_with = "specified")]
    install_budget_us: Option<NonZeroU64>,
}

#[derive(Clone, Copy, Debug)]
pub struct SkinSettings {
    pub pose_bytes: u64,
    pub install_budget_us: NonZeroU64,
}

impl Default for SkinSettings {
    fn default() -> Self {
        Self {
            pose_bytes: 32 << 20,
            install_budget_us: NonZeroU64::new(1_000).unwrap(),
        }
    }
}

impl BudgetOverrides {
    fn resolve(self, file: Self) -> Budgets {
        self.with_defaults(file, Budgets::default())
    }

    fn with_defaults(self, file: Self, defaults: Budgets) -> Budgets {
        Budgets {
            gpu_bytes: self
                .gpu_bytes
                .or(file.gpu_bytes)
                .unwrap_or(defaults.gpu_bytes),
            read_bytes: self
                .read_bytes
                .or(file.read_bytes)
                .unwrap_or(defaults.read_bytes),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WindowOverrides {
    #[serde(deserialize_with = "specified")]
    pub resolution: Option<Resolution>,
    #[serde(deserialize_with = "specified")]
    present_mode: Option<ViewerPresentMode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ViewerPresentMode {
    AutoVsync,
    AutoNoVsync,
}

impl From<ViewerPresentMode> for PresentMode {
    fn from(mode: ViewerPresentMode) -> Self {
        match mode {
            ViewerPresentMode::AutoVsync => Self::AutoVsync,
            ViewerPresentMode::AutoNoVsync => Self::AutoNoVsync,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProfilingOverrides {
    #[serde(deserialize_with = "specified")]
    mesh_attachments: Option<MeshAttachments>,
    #[serde(deserialize_with = "specified")]
    pub tracy: Option<bool>,
    #[serde(deserialize_with = "specified")]
    gpu_frame_timing: Option<bool>,
    #[serde(deserialize_with = "specified")]
    gpu_pass_rows: Option<bool>,
    #[serde(deserialize_with = "specified")]
    lighting_allocator: Option<bool>,
    #[serde(deserialize_with = "specified")]
    atmosphere_diffuse_proof_row: Option<NonZeroU64>,
    #[serde(deserialize_with = "specified")]
    shadow_cascade_diagnostics: Option<bool>,
    #[serde(deserialize_with = "specified")]
    camera_geometry_workload: Option<bool>,
    #[serde(deserialize_with = "specified")]
    c3_reuse_diagnostics: Option<bool>,
    #[serde(deserialize_with = "specified")]
    flight_first_turn_only: Option<bool>,
    #[serde(deserialize_with = "specified")]
    flight_settled_startup_capture: Option<bool>,
    #[serde(deserialize_with = "specified")]
    shadow_mask_bypass_cascade: Option<u32>,
    #[serde(deserialize_with = "specified")]
    startup_coverage: Option<bool>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum MeshAttachments {
    Summary,
    Placements,
}

#[derive(Clone, Copy, Default, Resource)]
pub struct ExteriorView {
    pub camera_far_meters: Option<f32>,
    pub atmosphere: Option<ExteriorAtmosphere>,
    pub water: Option<ExteriorWater>,
    pub shadows: Option<ExteriorShadows>,
}

#[derive(Resource, Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalSpotShadows {
    pub active_depth_bytes: u64,
    pub selection_budget_us: NonZeroU64,
    pub minimum_residency_ms: u64,
    pub priority_margin: f32,
    #[serde(default)]
    pub fade_ms: u64,
    #[serde(default)]
    pub receipts: bool,
}

impl ExteriorView {
    pub fn main_far(self) -> f32 {
        self.camera_far_meters
            .unwrap_or_else(|| PerspectiveProjection::default().far)
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExteriorAtmosphere {
    pub exposure_ev100: f32,
}

impl Default for ExteriorAtmosphere {
    fn default() -> Self {
        Self {
            exposure_ev100: 13.0,
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExteriorWater {
    pub roughness: f32,
    pub screen_reflections: bool,
    /// Incremental per-eye budget for temporal filtering of SSR donor radiance.
    pub screen_history: Option<WaterHistoryBudget>,
    /// Space-local elevation of the horizontal water to capture, shared by all coplanar patches.
    pub planar_height_meters: Option<f32>,
    /// Overrides the optional VFS planar mesh policy for this viewer session.
    #[serde(default, deserialize_with = "optional_object")]
    pub planar_mesh_lods: Option<PlanarMeshLodSettings>,
    /// Opt in to current shared forest packets in the ordinary planar camera.
    pub(crate) planar_forest_hlod: bool,
    /// Overrides the optional VFS compact planar policy for this viewer session.
    #[serde(default, deserialize_with = "optional_object")]
    pub(crate) compact_planar: Option<CompactPlanarPolicy>,
    /// Share a native directional map when the complete mirror and eye slices fit.
    pub planar_shared_directional_shadows: bool,
    pub planar_surface_shadows: bool,
    /// Incremental copy work and private D32 residency for certified mirror shadow draws.
    pub planar_shadow_retention: Option<MirrorShadowRetention>,
    pub planar_shadow_census: Option<MirrorShadowCensus>,
    /// Time for conservative bounds of this plane's current opaque donors.
    pub planar_donor_bounds_us: Option<std::num::NonZeroU32>,
    /// Admit source-owned bounds of prepared forward streamed terrain.
    pub planar_sealed_terrain_bounds: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanarMeshLodSettings {
    pub enabled: bool,
    #[serde(default)]
    pub receipts: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompactPlanarPolicy {
    #[serde(rename = "version", deserialize_with = "compact_planar_version")]
    _version: u32,
    pub resolution_divisor: NonZeroU32,
    pub target_bytes: NonZeroU64,
    #[serde(default)]
    pub reuse_held_image: bool,
    pub donor_cache: CompactDonorCache,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompactDonorCache {
    pub group: mundus_world::hlod::HlodGroupCell,
    pub reference_bytes: NonZeroU64,
    pub read_bytes: NonZeroU64,
    pub work_bytes: NonZeroU64,
    pub gpu_bytes: NonZeroU64,
    pub upload_bytes_per_frame: NonZeroU32,
}

fn compact_planar_version<'de, D: Deserializer<'de>>(de: D) -> Result<u32, D::Error> {
    let version = u32::deserialize(de)?;
    if version != 1 {
        return Err(<D::Error as serde::de::Error>::custom(format!(
            "unsupported compact planar record version {version}, expected 1"
        )));
    }
    Ok(version)
}

impl ExteriorWater {
    pub(crate) fn resolve_compact_planar(
        &mut self,
        world: &mundus_vfs::Vfs,
    ) -> Result<(), Box<dyn Error>> {
        const KEY: &str = "settings/compact-planar.json";
        if self.compact_planar.is_some() && self.planar_height_meters.is_none() {
            return Err("compact planar donor requires a configured planar water height".into());
        }
        if self.planar_height_meters.is_some() && self.compact_planar.is_none() {
            self.compact_planar = quality::optional(world, KEY)?
                .as_deref()
                .map(|bytes| quality::parse(KEY, bytes))
                .transpose()?;
        }
        Ok(())
    }

    pub(crate) fn resolve_planar_mesh_lods(
        &mut self,
        world: &mundus_vfs::Vfs,
    ) -> Result<(), Box<dyn Error>> {
        const KEY: &str = "settings/planar-mesh-lods.json";
        if self.planar_height_meters.is_some() && self.planar_mesh_lods.is_none() {
            self.planar_mesh_lods = quality::optional(world, KEY)?
                .as_deref()
                .map(|bytes| quality::parse(KEY, bytes))
                .transpose()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorShadowRetention {
    pub max_bytes: std::num::NonZeroU64,
    pub max_copy_us: std::num::NonZeroU32,
    pub estimated_copy_ns_per_kib: std::num::NonZeroU32,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorShadowCensus {
    pub delay_ms: u64,
    pub max_cpu_us: std::num::NonZeroU32,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaterHistoryBudget {
    pub max_bytes: u64,
    pub max_gpu_us: u32,
    pub estimated_ns_per_pixel: u32,
}

impl Default for ExteriorWater {
    fn default() -> Self {
        Self {
            roughness: 0.24,
            screen_reflections: false,
            screen_history: None,
            planar_height_meters: None,
            planar_mesh_lods: None,
            planar_forest_hlod: false,
            compact_planar: None,
            planar_shared_directional_shadows: true,
            planar_surface_shadows: false,
            planar_shadow_retention: None,
            planar_shadow_census: None,
            planar_donor_bounds_us: None,
            planar_sealed_terrain_bounds: false,
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExteriorShadows {
    pub cascade_count: usize,
    pub first_cascade_far_meters: f32,
    pub c3_receiver_culling: bool,
    pub(crate) cadence: Option<CascadeCadence>,
    pub hardware_2x2_main_eye: bool,
    pub(crate) local_lod_error_texels: f32,
    pub(crate) directional_lod_error_texels: f32,
    pub(crate) forest_hlod: Option<DirectionalForestHlod>,
    pub(crate) mixed_local_seed: Option<MixedLocalSeed>,
}

/// Refresh policy for guarded exterior C2 and C3 maps. An interval of one keeps
/// the corresponding cascade on its ordinary current-frame projection.
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CascadeCadence {
    c2_interval: NonZeroU32,
    c3_interval: NonZeroU32,
    max_age_seconds: f32,
    max_sun_error_texels: f32,
    #[serde(default)]
    max_deferred_static_span_texels: f32,
    guard_texels: f32,
}

impl From<CascadeCadence> for bevy::pbr::DirectionalCascadeCadence {
    fn from(policy: CascadeCadence) -> Self {
        Self {
            c2_interval: policy.c2_interval,
            c3_interval: policy.c3_interval,
            max_age_seconds: policy.max_age_seconds,
            max_sun_error_texels: policy.max_sun_error_texels,
            max_deferred_static_span_texels: policy.max_deferred_static_span_texels,
            guard_texels: policy.guard_texels,
        }
    }
}

/// Calibration of the admitted static work and per-frame seed build cost.
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MixedLocalSeed {
    pub min_static_triangles_per_megapixel: NonZeroU64,
    pub update_texels_per_frame: NonZeroU64,
    pub update_triangles_per_frame: NonZeroU64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectionalForestHlod {
    /// Maximum original stock draws checked in each physical cascade per frame.
    pub(crate) max_source_draws: NonZeroU32,
    /// Reuse positive stock intersections for unchanged prepared caster groups.
    #[serde(default)]
    pub(crate) visibility_replay: bool,
}

impl Default for ExteriorShadows {
    fn default() -> Self {
        Self {
            cascade_count: bevy::pbr::MAX_CASCADES_PER_LIGHT,
            first_cascade_far_meters: 40.0,
            c3_receiver_culling: false,
            cadence: None,
            hardware_2x2_main_eye: false,
            local_lod_error_texels: 0.5,
            directional_lod_error_texels: 0.5,
            forest_hlod: None,
            mixed_local_seed: None,
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerrainGrass {
    #[serde(deserialize_with = "specified")]
    pub radius_meters: Option<f32>,
    pub density_scale: f32,
    pub instance_gpu_bytes: NonZeroU32,
}

impl Default for TerrainGrass {
    fn default() -> Self {
        Self {
            radius_meters: None,
            density_scale: 1.0,
            instance_gpu_bytes: NonZeroU32::new(
                bevy_grass::GrassSettings::HIGH.instance_capacity
                    * bevy_grass::GrassSettings::INSTANCE_CAPACITY_BYTES,
            )
            .expect("the default upstream grass buffer is nonempty"),
        }
    }
}

const C3_TERRAIN_OMISSION_POLICY: &str = "settings/c3-terrain-omission.json";
const C3_TERRAIN_OMISSION_POLICY_BYTES: u64 = 64 << 10;

/// Read the startup optimizer policy from the mounted world inputs.
pub(crate) fn c3_terrain_omission_enabled(
    world: &mundus_vfs::Vfs,
    probe_pack: Option<&Path>,
) -> Result<bool, Box<dyn Error>> {
    use mundus_vfs::{Mount, Vfs};

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Policy {
        version: u32,
        enabled: bool,
    }

    // The opt-in proof mount is settings-only. The world VFS still owns the
    // exact input stamps used by cooked terrain and shadow derivatives.
    let probe = probe_pack
        .map(|path| Mount::packed(path).map(|mount| Vfs::new(vec![mount])))
        .transpose()?;
    let source = probe.as_ref().unwrap_or(world);
    let len = match source.resource_len(C3_TERRAIN_OMISSION_POLICY) {
        Ok(len) => len,
        Err(error) if probe.is_none() && error.kind() == io::ErrorKind::NotFound => {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    if len > C3_TERRAIN_OMISSION_POLICY_BYTES {
        return Err(format!("{C3_TERRAIN_OMISSION_POLICY} exceeds 64 KiB").into());
    }
    let bytes = source
        .read_range_exact_measured(C3_TERRAIN_OMISSION_POLICY, 0..len, len)?
        .bytes;
    let invalid = |error| format!("invalid {C3_TERRAIN_OMISSION_POLICY}: {error}");
    let mut deserializer = serde_json::Deserializer::from_slice(&bytes);
    let policy: Policy = object(&mut deserializer).map_err(invalid)?;
    deserializer.end().map_err(invalid)?;
    if policy.version != 1 {
        return Err(format!(
            "{C3_TERRAIN_OMISSION_POLICY} version {} is unsupported, expected 1",
            policy.version
        )
        .into());
    }
    Ok(policy.enabled)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticShadowLod {
    /// Ordinary geometry domain resolved from the mounted world's authenticated categories.
    pub category: Option<String>,
    /// Explicit membership for frozen diagnostic configurations.
    #[serde(default)]
    pub mesh_ids: Vec<String>,
    pub max_error_texels: f32,
    /// Alternate asset LOD tolerance for the outer directional cascade.
    pub c3_max_error_texels: Option<f32>,
    /// Maximum projected authored error for independent rigid opaque geometry in C2/C3.
    pub far_opaque_error_texels: Option<f32>,
    /// Check cooked source geometry and allow an explicit near-receiver refinement.
    #[serde(default)]
    pub independent_resident_lods: bool,
    /// Optional approximate 128/256 opaque forest packet in the primary C3 pass.
    pub forest_shadow_packet: Option<ForestShadowPacketPolicy>,
    /// Optional finer opaque groups for a strictly interior main C3 receiver interval.
    pub(crate) near_receiver_refinement: Option<NearReceiverShadowRefinement>,
    /// Select the primary C3 mesh candidates before view preparation and shadow queueing.
    #[serde(default)]
    pub primary_c3_lod_before_queue: bool,
    /// Private proof of one packed opaque writer in the primary C3 layer.
    pub selected_opaque_c3: Option<SelectedOpaqueC3>,
    /// Also select resident LODs for main-eye C2 and linked planar C2/C3.
    #[serde(default)]
    pub far_cascade_lods: bool,
    /// Request missing shadow tiers after visible coverage, using shared memory.
    #[serde(default)]
    pub prefetch: bool,
    #[serde(default)]
    pub retain_ready_tiers: bool,
    pub paired_mask_indices: Option<PairedMaskIndices>,
    /// Certify paired masked cards at the effective main C2 tier of this category.
    #[serde(default)]
    pub paired_mask_c2_category: bool,
    /// Certify exact paired LOD0 index ranges for main C2 masks from these mesh IDs.
    #[serde(default)]
    pub paired_mask_c2_mesh_ids: Vec<String>,
    /// Certify exact paired index ranges at the resident tiers used by main C3.
    #[serde(default)]
    pub paired_mask_c3_mesh_ids: Vec<String>,
    /// Certify exact paired ranges for the current linked mirror C3.
    #[serde(default)]
    pub paired_mask_mirror_c3_mesh_ids: Vec<String>,
    #[serde(default)]
    pub paired_mask_pipeline_at_draw: bool,
    pub cooked_upload: Option<CookedShadowUpload>,
    pub cooked_restore: Option<CookedShadowRestore>,
    pub cooked_c2_restore: Option<CookedShadowC2Restore>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NearReceiverShadowRefinement {
    pub receiver_depth_m: [f32; 2],
    pub max_groups: std::num::NonZeroU32,
    pub max_added_index_references: std::num::NonZeroU64,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MainForestDistanceLod {
    pub(crate) category: String,
    pub(crate) lod1_distance_m: f32,
    pub(crate) lod2_distance_m: f32,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestShadowPacketPolicy {
    pub mesh_id: String,
    pub child_distance_m: f64,
    pub min_sun_elevation_degrees: f32,
    pub parent_distance_m: f64,
    pub max_source_draws: NonZeroU32,
    pub max_rows: NonZeroU32,
    pub offer: bool,
    /// Capture independent stock commands and qualify a held direct C3 packet.
    #[serde(default)]
    pub held_stock_standby: bool,
    /// Reuse the exact stock C3 frustum result for held opaque originals.
    #[serde(default)]
    pub held_visibility_replay: bool,
    /// Native restore control, counted only after physical indexed packet draws.
    pub revoke_after: Option<NonZeroU32>,
}

impl StaticShadowLod {
    pub(crate) fn error_texels(&self, cascade: u32) -> f32 {
        if cascade == 3 {
            self.c3_max_error_texels.unwrap_or(self.max_error_texels)
        } else {
            self.max_error_texels
        }
    }

    pub(crate) fn check_cooked_source_geometry(&self) -> bool {
        self.independent_resident_lods && self.cooked_upload.is_some()
    }

    pub(crate) fn ordinary_receiver_refinement(&self) -> Option<NearReceiverShadowRefinement> {
        self.near_receiver_refinement.filter(|_| {
            self.independent_resident_lods
                && self.cooked_upload.is_none()
                && self.cooked_restore.is_none()
                && self.cooked_c2_restore.is_none()
                && self.selected_opaque_c3.is_none()
                && !self.has_paired_mask()
        })
    }

    pub fn restore_upload(&self) -> Option<CookedShadowUpload> {
        let mut full = self.cooked_upload?;
        if let Some(selected) = &self.selected_opaque_c3 {
            full.gpu_bytes =
                NonZeroU32::new(full.gpu_bytes.get().checked_sub(selected.gpu_bytes.get())?)?;
        }
        Some(full)
    }

    pub(crate) fn has_paired_mask(&self) -> bool {
        self.paired_mask_indices.is_some()
            || !self.paired_mask_c2_mesh_ids.is_empty()
            || !self.paired_mask_c3_mesh_ids.is_empty()
            || !self.paired_mask_mirror_c3_mesh_ids.is_empty()
    }

    pub(crate) fn prepares_paired_masks(&self) -> bool {
        self.paired_mask_c2_category || self.has_paired_mask()
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedOpaqueC3 {
    pub page: Option<mundus_world::PlacementPageId>,
    pub mesh: String,
    pub ordered_pose_hash: Option<String>,
    /// All certified static groups of the named opaque mesh on each listed page.
    #[serde(default)]
    pub pages: Vec<mundus_world::PlacementPageId>,
    /// A page cohort waits for every group to use this effective packed tier.
    pub effective_level: Option<usize>,
    /// Optional exact primary cascade layout for a stationary native qualification hold.
    pub clip_from_world_bits: Option<[u32; 16]>,
    pub offer: bool,
    /// Keep the same GPU partition and physical publisher while measuring ordinary stock.
    #[serde(default)]
    pub skip_warmup: bool,
    /// Withdraw after this many admitted frames for a same-run stock restoration.
    pub revoke_after: Option<NonZeroU32>,
    /// Dedicated cap taken out of the configured cooked GPU grant.
    pub gpu_bytes: NonZeroU32,
}

impl SelectedOpaqueC3 {
    fn valid_selection(&self) -> bool {
        if self.skip_warmup && self.offer {
            return false;
        }
        match (&self.page, &self.ordered_pose_hash, self.effective_level) {
            (Some(_), Some(hash), None) => {
                self.pages.is_empty() && blake3::Hash::from_hex(hash).is_ok()
            }
            (None, None, Some(_)) => {
                !self.pages.is_empty()
                    && self
                        .pages
                        .iter()
                        .collect::<std::collections::BTreeSet<_>>()
                        .len()
                        == self.pages.len()
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod selected_c3_tests {
    use super::SelectedOpaqueC3;
    #[test]
    fn complete_page_cohort_is_unique_tiered_and_can_hold_cold_stock() {
        let mut target: SelectedOpaqueC3 = serde_json::from_value(serde_json::json!({
            "mesh":"oak", "pages":[{"cell":[3,8],"shard":0},{"cell":[4,8],"shard":0}],
            "effective_level":1,"offer":false,"skip_warmup":true,"gpu_bytes":256
        }))
        .unwrap();
        assert!(target.valid_selection());
        target.offer = true;
        assert!(!target.valid_selection());
        target.skip_warmup = false;
        assert!(target.valid_selection());
        target.pages.push(target.pages[0]);
        assert!(!target.valid_selection());
        target.pages.pop();
        target.effective_level = None;
        assert!(!target.valid_selection());
        target.page = Some(target.pages[0]);
        target.ordered_pose_hash = Some("00".repeat(32));
        assert!(!target.valid_selection());
        target.pages.clear();
        assert!(target.valid_selection());
    }
}

/// Opt-in warm-up of the immutable cooked rigid caster arena.
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CookedShadowUpload {
    pub texel_meters: f64,
    pub tile_links: NonZeroU32,
    pub packet_bytes: NonZeroU32,
    pub gpu_bytes: NonZeroU32,
    pub upload_write_bytes: NonZeroU32,
    pub upload_write_bound_us: NonZeroU32,
    pub upload_in_flight_bytes: NonZeroU32,
    pub upload_budget_us: NonZeroU32,
    pub raster: Option<CookedShadowRaster>,
}

/// Offline native restoration of the immutable static atlas.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CookedShadowRestore {
    pub pack: std::path::PathBuf,
    pub catalog_bytes: NonZeroU64,
    pub read_bytes: NonZeroU64,
    pub staging_bytes: NonZeroU64,
    /// Limit for already-confirmed mask tails without current camera demand.
    pub shadow_tail_retention_bytes: Option<NonZeroU64>,
    #[serde(default)]
    pub mode: CookedShadowRestoreMode,
    /// Restore the exact current C2 footprint within this physical layer cap.
    pub c2_resident_layers: Option<NonZeroU32>,
    /// Maximum independently fenced C2 uploads. The physical allowance can
    /// admit fewer. An omitted value preserves serial submission.
    pub c2_in_flight_layers: Option<NonZeroU32>,
    /// Replenish the C2 I/O bucket over this duration. Read bytes set the
    /// burst and the refill per interval. Omit for the cumulative grant.
    pub c2_read_window_ms: Option<NonZeroU32>,
}

/// One simultaneously owned C2 atlas with its own packed grid and cap.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CookedShadowC2Restore {
    pub source: CookedShadowRestore,
    pub texel_meters: f64,
    pub atlas_bytes: NonZeroU32,
    /// Allow the reciprocal planar camera to request and read the same C2 atlas.
    #[serde(default)]
    pub linked_mirror: bool,
}

impl CookedShadowC2Restore {
    pub(crate) fn partition(
        &self,
        c3: &CookedShadowRestore,
        upload: CookedShadowUpload,
    ) -> Option<(CookedShadowUpload, CookedShadowUpload)> {
        let raster = upload.raster?;
        let early = raster
            .receiver
            .filter(|receiver| receiver.early_complete_c3)?;
        if c3.c2_resident_layers.is_some()
            || c3.c2_in_flight_layers.is_some()
            || c3.c2_read_window_ms.is_some()
            || c3.mode != CookedShadowRestoreMode::Fenced
            || self.source.c2_resident_layers.is_none()
            || self.source.shadow_tail_retention_bytes.is_some()
            || self.source.mode != CookedShadowRestoreMode::Fenced
            || self.source.pack.as_os_str().is_empty()
            || !self.texel_meters.is_finite()
            || self.texel_meters <= 0.
            || self.texel_meters == upload.texel_meters
        {
            return None;
        }
        let resolve_bytes = u64::from(early.table_bytes.get()) + 80;
        let c2_bytes =
            u64::from(self.atlas_bytes.get()).checked_add(self.source.staging_bytes.get())?;
        let c3_bytes = u64::from(upload.gpu_bytes.get())
            .checked_sub(c2_bytes)?
            .checked_sub((1 + u64::from(self.linked_mirror)) * resolve_bytes)?;
        let c3_required = u64::from(raster.atlas_bytes.get())
            .checked_add(c3.staging_bytes.get())?
            .checked_add(2 * resolve_bytes)?;
        if c3_bytes < c3_required {
            return None;
        }
        let c3_upload = CookedShadowUpload {
            gpu_bytes: NonZeroU32::new(u32::try_from(c3_bytes).ok()?)?,
            ..upload
        };
        let c2_upload = CookedShadowUpload {
            gpu_bytes: NonZeroU32::new(u32::try_from(c2_bytes).ok()?)?,
            texel_meters: self.texel_meters,
            raster: Some(CookedShadowRaster {
                atlas_bytes: self.atlas_bytes,
                receiver: None,
                ..raster
            }),
            ..upload
        };
        Some((c3_upload, c2_upload))
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CookedShadowRestoreMode {
    // Retain the default of the original offline verification fixture.
    #[default]
    VerifyBitwise,
    Fenced,
}

/// Measured upper bounds for private directional tile raster work.
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CookedShadowRaster {
    pub atlas_bytes: NonZeroU32,
    pub staging_bytes: NonZeroU32,
    pub update_budget_us: NonZeroU32,
    pub fixed_ns: NonZeroU32,
    pub ns_per_index: f64,
    pub planning_budget_us: NonZeroU32,
    pub receiver: Option<CookedShadowReceiver>,
}

/// Reversible surface comparison with a separately owned live shadow array.
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CookedShadowReceiver {
    /// Use the completed whole authored exterior C3 atlas before shadow queue.
    /// Authored LOD0 and alpha sampling are an approximate reference profile.
    #[serde(default)]
    pub early_complete_c3: bool,
    pub overlay_bytes: NonZeroU32,
    pub table_bytes: NonZeroU32,
    pub membership_budget_us: NonZeroU32,
    pub prepare_budget_us: NonZeroU32,
    pub overlay_budget_us: NonZeroU32,
}

/// One packed mesh tier to certify for two-sided depth-only card rendering.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedMaskIndices {
    pub mesh_id: String,
    pub level: usize,
}

pub struct Settings {
    pub(crate) memory: crate::memory::Settings,
    pub lighting: LightingSettings,
    pub lighting_from_config: bool,
    pub ray_irradiance: Option<crate::rtgi::Settings>,
    pub dlaa: bool,
    pub atmosphere_environment_reuse: bool,
    pub atmosphere_lut_reuse: bool,
    pub atmosphere_stable_aerial_rays: bool,
    pub atmosphere_diffuse_filter: AtmosphereDiffuseFilter,
    pub static_shadow_lod: Option<StaticShadowLod>,
    pub skin: SkinSettings,
    pub mesh_attachments: MeshAttachments,
    pub static_mesh_batch: bool,
    pub static_mesh_batch_cell_meters: NonZeroU32,
    pub static_mesh_batch_spatial_lod: bool,
    pub main_spatial_middle_lod: bool,
    pub main_spatial_visual_projection: bool,
    pub(crate) coarse_visual_retention:
        Option<crate::forest_tier_startup::visual::CoarseRetentionMode>,
    pub(crate) main_forest_distance_lod: Option<MainForestDistanceLod>,
    pub(crate) main_forest_regional_lod: forest_lod::RegionalLodOverrides,
    pub static_mesh_batch_deferred: bool,
    pub mesh_schedule_budget_us: NonZeroU64,
    pub placement_page_apply_budget_us: NonZeroU64,
    pub placement_page_read_bytes: NonZeroU64,
    pub placement_page_jobs: usize,
    pub texture: Budgets,
    pub texture_read_ahead: bool,
    pub texture_retention: Option<texture_retention::TextureRetention>,
    pub mesh: Budgets,
    pub terrain: Budgets,
    pub terrain_coarse_jobs: usize,
    pub terrain_publish_before_motion: bool,
    pub terrain_detail_radius_meters: f32,
    pub terrain_edit_capture_budget_us: NonZeroU64,
    pub terrain_residency_budget_us: NonZeroU64,
    pub terrain_overview_stall_timeout_ms: NonZeroU64,
    pub terrain_overview: Budgets,
    pub resolution: WindowResolution,
    pub present_mode: PresentMode,
    pub exterior_view: ExteriorView,
    pub local_spot_shadows: Option<LocalSpotShadows>,
    pub terrain_colors: BTreeMap<u16, [f32; 3]>,
    pub terrain_grass: Option<TerrainGrass>,
    pub load_delay: Duration,
    pub tracy: bool,
    pub gpu_frame_timing: bool,
    pub gpu_pass_rows: bool,
    pub lighting_allocator: bool,
    pub atmosphere_diffuse_proof_row: Option<NonZeroU64>,
    pub shadow_cascade_diagnostics: bool,
    pub camera_geometry_workload: bool,
    pub c3_reuse_diagnostics: bool,
    pub flight_first_turn_only: bool,
    pub flight_settled_startup_capture: bool,
    pub shadow_mask_bypass_cascade: Option<u32>,
    pub startup_coverage: bool,
}

impl Overrides {
    fn from_json(bytes: &[u8]) -> serde_json::Result<Self> {
        let mut deserializer = serde_json::Deserializer::from_slice(bytes);
        let config = object(&mut deserializer)?;
        deserializer.end()?;
        Ok(config)
    }

    fn read(path: &Path) -> Result<Self, Box<dyn Error>> {
        let bytes = fs::read(path)
            .map_err(|error| format!("could not read viewer config {}: {error}", path.display()))?;
        Self::from_json(&bytes)
            .map_err(|error| format!("invalid viewer config {}: {error}", path.display()).into())
    }

    pub fn resolve(
        self,
        path: Option<&Path>,
        terrain_edit_route: bool,
        terrain_flight_route: bool,
    ) -> Result<Settings, Box<dyn Error>> {
        let file = path.map(Self::read).transpose()?.unwrap_or_default();
        let defaults = SkinSettings::default();
        let mut terrain_colors = file.terrain_colors;
        terrain_colors.extend(self.terrain_colors);
        let settings = Settings {
            memory: self.memory.or(file.memory).unwrap_or_default(),
            lighting_from_config: self.lighting.is_some() || file.lighting.is_some(),
            lighting: self.lighting.or(file.lighting).unwrap_or_default(),
            ray_irradiance: self.ray_irradiance.or(file.ray_irradiance),
            dlaa: self.dlaa.or(file.dlaa).unwrap_or(false),
            skin: SkinSettings {
                pose_bytes: self
                    .skin
                    .pose_bytes
                    .or(file.skin.pose_bytes)
                    .unwrap_or(defaults.pose_bytes),
                install_budget_us: self
                    .skin
                    .install_budget_us
                    .or(file.skin.install_budget_us)
                    .unwrap_or(defaults.install_budget_us),
            },
            mesh_attachments: self
                .profiling
                .mesh_attachments
                .or(file.profiling.mesh_attachments)
                .unwrap_or(if terrain_flight_route {
                    MeshAttachments::Summary
                } else {
                    MeshAttachments::Placements
                }),
            static_mesh_batch: self
                .static_mesh_batch
                .or(file.static_mesh_batch)
                .unwrap_or_default(),
            static_mesh_batch_cell_meters: file
                .static_mesh_batch_cell_meters
                .unwrap_or(DEFAULT_STATIC_MESH_BATCH_CELL_METERS),
            static_mesh_batch_spatial_lod: file.static_mesh_batch_spatial_lod.unwrap_or(false),
            main_spatial_middle_lod: file.main_spatial_middle_lod.unwrap_or(false),
            main_spatial_visual_projection: file.main_spatial_visual_projection.unwrap_or(false),
            coarse_visual_retention: file.coarse_visual_retention,
            main_forest_distance_lod: self
                .main_forest_distance_lod
                .or(file.main_forest_distance_lod),
            main_forest_regional_lod: self
                .main_forest_regional_lod
                .or(file.main_forest_regional_lod)
                .unwrap_or_default(),
            static_mesh_batch_deferred: self
                .static_mesh_batch_deferred
                .or(file.static_mesh_batch_deferred)
                .unwrap_or(false),
            texture: self.texture.resolve(file.texture),
            texture_read_ahead: self
                .texture_read_ahead
                .or(file.texture_read_ahead)
                .unwrap_or(true),
            texture_retention: self.texture_retention.or(file.texture_retention),
            mesh: self.mesh.resolve(file.mesh),
            mesh_schedule_budget_us: self
                .mesh_schedule_budget_us
                .or(file.mesh_schedule_budget_us)
                .unwrap_or(DEFAULT_MESH_SCHEDULE_BUDGET_US),
            placement_page_apply_budget_us: self
                .placement_page_apply_budget_us
                .or(file.placement_page_apply_budget_us)
                .unwrap_or(DEFAULT_PLACEMENT_PAGE_APPLY_BUDGET_US),
            placement_page_read_bytes: self
                .placement_page_read_bytes
                .or(file.placement_page_read_bytes)
                .unwrap_or(DEFAULT_PLACEMENT_PAGE_READ_BYTES),
            placement_page_jobs: self
                .placement_page_jobs
                .or(file.placement_page_jobs)
                .unwrap_or(DEFAULT_PLACEMENT_PAGE_JOBS),
            terrain: self.terrain.resolve(file.terrain),
            terrain_coarse_jobs: self
                .terrain_coarse_jobs
                .or(file.terrain_coarse_jobs)
                .unwrap_or(1),
            terrain_publish_before_motion: self
                .terrain_publish_before_motion
                .or(file.terrain_publish_before_motion)
                .unwrap_or(false),
            terrain_detail_radius_meters: self
                .terrain_detail_radius_meters
                .or(file.terrain_detail_radius_meters)
                .unwrap_or(DEFAULT_TERRAIN_DETAIL_RADIUS_METERS),
            terrain_edit_capture_budget_us: self
                .terrain_edit_capture_budget_us
                .or(file.terrain_edit_capture_budget_us)
                .unwrap_or(DEFAULT_TERRAIN_EDIT_CAPTURE_BUDGET_US),
            terrain_residency_budget_us: self
                .terrain_residency_budget_us
                .or(file.terrain_residency_budget_us)
                .unwrap_or(DEFAULT_TERRAIN_RESIDENCY_BUDGET_US),
            terrain_overview_stall_timeout_ms: self
                .terrain_overview_stall_timeout_ms
                .or(file.terrain_overview_stall_timeout_ms)
                .unwrap_or(DEFAULT_TERRAIN_OVERVIEW_STALL_TIMEOUT_MS),
            terrain_overview: self.terrain_overview.with_defaults(
                file.terrain_overview,
                Budgets {
                    gpu_bytes: 8 << 20,
                    read_bytes: 1 << 20,
                },
            ),
            resolution: self
                .window
                .resolution
                .or(file.window.resolution)
                .map_or_else(
                    || (960, 600).into(),
                    |[width, height]| {
                        WindowResolution::new(width.get(), height.get())
                            .with_scale_factor_override(1.0)
                    },
                ),
            present_mode: file
                .window
                .present_mode
                .map(PresentMode::from)
                .unwrap_or_default(),
            exterior_view: ExteriorView {
                camera_far_meters: self.camera_far_meters.or(file.camera_far_meters),
                atmosphere: self.exterior_atmosphere.or(file.exterior_atmosphere),
                water: self.exterior_water.or(file.exterior_water),
                shadows: self.exterior_shadows.or(file.exterior_shadows),
            },
            local_spot_shadows: self.local_spot_shadows.or(file.local_spot_shadows),
            static_shadow_lod: self.static_shadow_lod.or(file.static_shadow_lod),
            terrain_colors,
            terrain_grass: self.terrain_grass.or(file.terrain_grass),
            load_delay: Duration::from_millis(
                self.load_delay_ms
                    .or(file.load_delay_ms)
                    .unwrap_or(if terrain_edit_route { 80 } else { 0 }),
            ),
            startup_coverage: self
                .profiling
                .startup_coverage
                .or(file.profiling.startup_coverage)
                .unwrap_or(false),
            gpu_frame_timing: self
                .profiling
                .gpu_frame_timing
                .or(file.profiling.gpu_frame_timing)
                .unwrap_or(false),
            atmosphere_diffuse_filter: self
                .atmosphere_diffuse_filter
                .or(file.atmosphere_diffuse_filter)
                .unwrap_or_default(),
            atmosphere_lut_reuse: self
                .atmosphere_lut_reuse
                .or(file.atmosphere_lut_reuse)
                .unwrap_or(false),
            atmosphere_stable_aerial_rays: self
                .atmosphere_stable_aerial_rays
                .or(file.atmosphere_stable_aerial_rays)
                .unwrap_or(false),
            atmosphere_environment_reuse: self
                .atmosphere_environment_reuse
                .or(file.atmosphere_environment_reuse)
                .unwrap_or(false),
            atmosphere_diffuse_proof_row: self
                .profiling
                .atmosphere_diffuse_proof_row
                .or(file.profiling.atmosphere_diffuse_proof_row),
            lighting_allocator: self
                .profiling
                .lighting_allocator
                .or(file.profiling.lighting_allocator)
                .unwrap_or(false),
            gpu_pass_rows: self
                .profiling
                .gpu_pass_rows
                .or(file.profiling.gpu_pass_rows)
                .unwrap_or(false),
            shadow_cascade_diagnostics: self
                .profiling
                .shadow_cascade_diagnostics
                .or(file.profiling.shadow_cascade_diagnostics)
                .unwrap_or(false),
            camera_geometry_workload: self
                .profiling
                .camera_geometry_workload
                .or(file.profiling.camera_geometry_workload)
                .unwrap_or(false),
            shadow_mask_bypass_cascade: self
                .profiling
                .shadow_mask_bypass_cascade
                .or(file.profiling.shadow_mask_bypass_cascade),
            c3_reuse_diagnostics: self
                .profiling
                .c3_reuse_diagnostics
                .or(file.profiling.c3_reuse_diagnostics)
                .unwrap_or(false),
            flight_first_turn_only: self
                .profiling
                .flight_first_turn_only
                .or(file.profiling.flight_first_turn_only)
                .unwrap_or(false),
            flight_settled_startup_capture: self
                .profiling
                .flight_settled_startup_capture
                .or(file.profiling.flight_settled_startup_capture)
                .unwrap_or(false),
            tracy: self
                .profiling
                .tracy
                .or(file.profiling.tracy)
                .unwrap_or(false),
        };
        settings.lighting.validate()?;
        if let Some(ray) = &settings.ray_irradiance {
            ray.validate()?;
        }
        if settings.dlaa && !cfg!(feature = "dlaa") {
            return Err("dlaa requires a viewer built with --features dlaa".into());
        }
        if !(0.0..=1024.0).contains(&settings.terrain_detail_radius_meters) {
            return Err("terrain_detail_radius_meters must be between 0 and 1024".into());
        }
        if !(1..=MAX_PLACEMENT_PAGE_JOBS).contains(&settings.placement_page_jobs) {
            return Err(format!(
                "placement_page_jobs must be between 1 and {MAX_PLACEMENT_PAGE_JOBS}"
            )
            .into());
        }
        if !(1..=MAX_TERRAIN_COARSE_JOBS).contains(&settings.terrain_coarse_jobs) {
            return Err(format!(
                "terrain_coarse_jobs must be between 1 and {MAX_TERRAIN_COARSE_JOBS}"
            )
            .into());
        }
        if settings
            .exterior_view
            .camera_far_meters
            .is_some_and(|far| !far.is_finite() || far <= crate::portal::MAIN_NEAR)
        {
            return Err(format!(
                "camera_far_meters must be finite and greater than {}",
                crate::portal::MAIN_NEAR
            )
            .into());
        }
        if let Some(atmosphere) = settings.exterior_view.atmosphere {
            let exposure = Exposure {
                ev100: atmosphere.exposure_ev100,
            }
            .exposure();
            if !exposure.is_finite() || exposure <= 0.0 {
                return Err(
                    "exterior_atmosphere.exposure_ev100 must produce a finite positive exposure"
                        .into(),
                );
            }
        }
        if let Some(water) = settings.exterior_view.water
            && !(0.0..=1.0).contains(&water.roughness)
        {
            return Err("exterior_water.roughness must be between 0 and 1".into());
        }
        if let Some(water) = settings.exterior_view.water
            && let Some(budget) = water.screen_history
            && (!water.screen_reflections || budget.estimated_ns_per_pixel == 0)
        {
            return Err("exterior_water.screen_history requires screen_reflections and a positive estimated_ns_per_pixel".into());
        }
        if settings.exterior_view.water.is_some_and(|water| {
            water.planar_mesh_lods.is_some() && water.planar_height_meters.is_none()
        }) {
            return Err("exterior_water.planar_mesh_lods requires planar_height_meters".into());
        }
        if settings
            .exterior_view
            .water
            .is_some_and(|water| water.planar_forest_hlod && water.planar_height_meters.is_none())
        {
            return Err("exterior_water.planar_forest_hlod requires planar_height_meters".into());
        }
        if settings.exterior_view.water.is_some_and(|water| {
            water.planar_shadow_census.is_some() && water.planar_shadow_retention.is_none()
        }) {
            return Err(
                "exterior_water.planar_shadow_census requires planar_shadow_retention".into(),
            );
        }
        if settings.exterior_view.water.is_some_and(|water| {
            water.planar_shadow_retention.is_some() && water.planar_height_meters.is_none()
        }) {
            return Err(
                "exterior_water.planar_shadow_retention requires planar_height_meters".into(),
            );
        }
        if settings.exterior_view.water.is_some_and(|water| {
            water.planar_donor_bounds_us.is_some() && !water.planar_surface_shadows
        }) {
            return Err(
                "exterior_water.planar_donor_bounds_us requires planar_surface_shadows".into(),
            );
        }
        if settings.exterior_view.water.is_some_and(|water| {
            water.planar_sealed_terrain_bounds && water.planar_donor_bounds_us.is_none()
        }) {
            return Err(
                "exterior_water.planar_sealed_terrain_bounds requires planar_donor_bounds_us"
                    .into(),
            );
        }
        if settings.exterior_view.water.is_some_and(|water| {
            water.planar_surface_shadows && water.planar_height_meters.is_none()
        }) {
            return Err(
                "exterior_water.planar_surface_shadows requires planar_height_meters".into(),
            );
        }
        if settings.exterior_view.water.is_some_and(|water| {
            (water.screen_reflections || water.planar_height_meters.is_some())
                && settings.exterior_view.atmosphere.is_none()
        }) {
            return Err("exterior water reflections require the HDR camera and environment map from exterior_atmosphere".into());
        }
        if settings.exterior_view.shadows.is_some_and(|shadows| {
            !shadows.local_lod_error_texels.is_finite() || shadows.local_lod_error_texels <= 0.
        }) {
            return Err(
                "exterior_shadows.local_lod_error_texels must be finite and positive".into(),
            );
        }
        if settings.exterior_view.shadows.is_some_and(|shadows| {
            !shadows.directional_lod_error_texels.is_finite()
                || shadows.directional_lod_error_texels <= 0.
        }) {
            return Err(
                "exterior_shadows.directional_lod_error_texels must be finite and positive".into(),
            );
        }
        if let Some(lod) = &settings.static_shadow_lod {
            if lod.forest_shadow_packet.is_some() && !lod.primary_c3_lod_before_queue {
                return Err(
                    "forest_shadow_packet requires a current pre-queue primary C3 selector".into(),
                );
            }
            if let Some(target) = &lod.selected_opaque_c3 {
                let allowed = lod.cooked_upload.is_some_and(|upload| {
                    let Some(raster) = upload.raster else {
                        return false;
                    };
                    raster
                        .receiver
                        .is_some_and(|receiver| receiver.early_complete_c3)
                        && target.gpu_bytes < upload.gpu_bytes
                        && target.gpu_bytes.get() > raster.staging_bytes.get()
                });
                if !allowed
                    || !lod.primary_c3_lod_before_queue
                    || target.mesh.is_empty()
                    || !target.valid_selection()
                {
                    return Err("selected_opaque_c3 requires a packed writer, early C3 LOD, early receiver and a bounded GPU partition".into());
                }
            }
            if lod
                .cooked_c2_restore
                .as_ref()
                .is_some_and(|c2| c2.source.shadow_tail_retention_bytes.is_some())
                || lod.cooked_restore.as_ref().is_some_and(|restore| {
                    restore.c2_resident_layers.is_some()
                        && restore.shadow_tail_retention_bytes.is_some()
                })
            {
                return Err(
                    "shadow_tail_retention_bytes applies only to a restored C3 source".into(),
                );
            }
            if let Some(c2) = &lod.cooked_c2_restore
                && lod
                    .cooked_restore
                    .as_ref()
                    .zip(lod.restore_upload())
                    .and_then(|(c3, upload)| c2.partition(c3, upload))
                    .is_none()
            {
                return Err("a simultaneous C2 restore requires fenced C2 and C3 sources, an exact distinct pitch and a shared GPU byte grant for both atlases, staging and three resolves".into());
            }
            if lod.cooked_restore.as_ref().is_some_and(|restore| {
                restore.c2_resident_layers.is_some()
                    && restore.mode != CookedShadowRestoreMode::Fenced
            }) {
                return Err("current C2 atlas residency requires fenced restore mode".into());
            }
            if lod.cooked_restore.as_ref().is_some_and(|restore| {
                restore.c2_resident_layers.is_none()
                    && (restore.c2_in_flight_layers.is_some()
                        || restore.c2_read_window_ms.is_some())
            }) {
                return Err("C2 upload and read window settings require C2 residency".into());
            }
            if let Some(restore) = &lod.cooked_restore
                && (restore.pack.as_os_str().is_empty()
                    || !lod
                        .cooked_upload
                        .and_then(|upload| upload.raster)
                        .is_some_and(|raster| {
                            raster
                                .receiver
                                .is_none_or(|receiver| receiver.early_complete_c3)
                        }))
            {
                return Err("cooked shadow restore requires an isolated pack and the cooked raster layout; only the complete C3 receiver is supported".into());
            }
            if lod
                .cooked_restore
                .as_ref()
                .is_some_and(|restore| restore.shadow_tail_retention_bytes.is_some())
                && !lod
                    .cooked_upload
                    .and_then(|upload| upload.raster)
                    .and_then(|raster| raster.receiver)
                    .is_some_and(|receiver| receiver.early_complete_c3)
            {
                return Err(
                    "shadow_tail_retention_bytes requires the complete restored C3 receiver".into(),
                );
            }
            if let Some(upload) = lod.cooked_upload
                && (!upload.texel_meters.is_finite()
                    || upload.texel_meters <= 0.
                    || upload.upload_write_bytes.get() < wgpu::COPY_BYTES_PER_ROW_ALIGNMENT
                    || upload.upload_in_flight_bytes.get() < wgpu::COPY_BYTES_PER_ROW_ALIGNMENT
                    || upload.upload_write_bound_us > upload.upload_budget_us
                    || upload.raster.is_some_and(|raster| {
                        !raster.ns_per_index.is_finite()
                            || raster.ns_per_index <= 0.
                            || u64::from(raster.fixed_ns.get())
                                >= 1000 * u64::from(raster.update_budget_us.get())
                            || raster.receiver.is_some_and(|receiver| {
                                receiver.table_bytes.get() < 144
                                    || receiver.table_bytes.get() % 16 != 0
                            })
                    }))
            {
                return Err("cooked shadow uploads need a positive texel pitch, aligned copy capacity and a write bound within the time budget".into());
            }
            if !lod.max_error_texels.is_finite() || lod.max_error_texels <= 0.0 {
                return Err(
                    "static_shadow_lod.max_error_texels must be finite and positive".into(),
                );
            }
            if lod
                .c3_max_error_texels
                .is_some_and(|limit| !limit.is_finite() || limit <= 0.0)
            {
                return Err(
                    "static_shadow_lod.c3_max_error_texels must be finite and positive".into(),
                );
            }
            if lod
                .far_opaque_error_texels
                .is_some_and(|limit| !limit.is_finite() || limit <= 0.)
            {
                return Err(
                    "static_shadow_lod.far_opaque_error_texels must be finite and positive".into(),
                );
            }
            if lod.near_receiver_refinement.is_some_and(|policy| {
                let [near, far] = policy.receiver_depth_m;
                !near.is_finite() || !far.is_finite() || near < 0. || far <= near
            }) {
                return Err("static_shadow_lod.near_receiver_refinement needs a finite increasing receiver_depth_m".into());
            }
            let mut ids = std::collections::HashSet::new();
            let opaque_only = lod.far_opaque_error_texels.is_some()
                && lod.category.is_none()
                && lod.mesh_ids.is_empty();
            if (!opaque_only && lod.category.is_some() != lod.mesh_ids.is_empty())
                || lod.category.as_ref().is_some_and(|id| id.trim().is_empty())
                || lod
                    .mesh_ids
                    .iter()
                    .any(|id| id.trim().is_empty() || !ids.insert(id))
            {
                return Err(
                    "static_shadow_lod requires a category, distinct nonempty mesh IDs, or a far opaque error limit".into(),
                );
            }
            if lod.paired_mask_pipeline_at_draw && lod.paired_mask_indices.is_none() {
                return Err(
                    "static_shadow_lod.paired_mask_pipeline_at_draw needs paired_mask_indices"
                        .into(),
                );
            }
            if lod.paired_mask_c2_category
                && (lod.category.is_none() || !lod.paired_mask_c2_mesh_ids.is_empty())
            {
                return Err("static_shadow_lod.paired_mask_c2_category requires a category and cannot be combined with paired_mask_c2_mesh_ids".into());
            }
            if let Some(card) = &lod.paired_mask_indices
                && lod.category.is_none()
                && !ids.contains(&card.mesh_id)
            {
                return Err(
                    "static_shadow_lod.paired_mask_indices.mesh_id must be in mesh_ids".into(),
                );
            }
            let mut paired_ids = std::collections::HashSet::new();
            for (field, mesh_ids) in [
                ("paired_mask_c2_mesh_ids", &lod.paired_mask_c2_mesh_ids),
                ("paired_mask_c3_mesh_ids", &lod.paired_mask_c3_mesh_ids),
                (
                    "paired_mask_mirror_c3_mesh_ids",
                    &lod.paired_mask_mirror_c3_mesh_ids,
                ),
            ] {
                paired_ids.clear();
                if mesh_ids.iter().any(|id| {
                    (lod.category.is_none() && !ids.contains(id))
                        || id.trim().is_empty()
                        || !paired_ids.insert(id)
                }) {
                    return Err(format!(
                        "static_shadow_lod.{field} requires distinct IDs from mesh_ids"
                    )
                    .into());
                }
            }
        }
        if let Some(shadows) = settings.exterior_view.shadows {
            let max_cascades = bevy::pbr::MAX_CASCADES_PER_LIGHT;
            if let Some(cadence) = shadows.cadence {
                if shadows.cascade_count != 4 {
                    return Err("exterior_shadows.cadence requires four cascades".into());
                }
                if !bevy::pbr::DirectionalCascadeCadence::from(cadence).is_valid() {
                    return Err("exterior_shadows.cadence max_age_seconds, max_sun_error_texels and guard_texels must be finite and positive".into());
                }
            }
            if !(1..=max_cascades).contains(&shadows.cascade_count) {
                return Err(format!(
                    "exterior_shadows.cascade_count must be between 1 and {max_cascades}"
                )
                .into());
            }
            if !shadows.first_cascade_far_meters.is_finite()
                || shadows.first_cascade_far_meters <= crate::portal::MAIN_NEAR
            {
                return Err(format!(
                    "exterior_shadows.first_cascade_far_meters must be finite and greater than {}",
                    crate::portal::MAIN_NEAR
                )
                .into());
            }
        }
        for (id, color) in &settings.terrain_colors {
            if color
                .iter()
                .any(|component| !(0.0..=1.0).contains(component))
            {
                return Err(format!(
                    "terrain_colors.{id} must contain three sRGB components from 0 to 1"
                )
                .into());
            }
        }
        if let Some(policy) = settings.local_spot_shadows
            && !(0.0..=1.0).contains(&policy.priority_margin)
        {
            return Err("local_spot_shadows.priority_margin must be finite and in [0, 1]".into());
        }
        if let Some(grass) = settings.terrain_grass {
            if grass
                .radius_meters
                .is_some_and(|radius| !radius.is_finite() || radius < 1.0)
            {
                return Err("terrain_grass.radius_meters must be finite and at least 1".into());
            }
            if !(0.0 < grass.density_scale && grass.density_scale <= 1.0) {
                return Err(
                    "terrain_grass.density_scale must be greater than 0 and at most 1".into(),
                );
            }
            let bytes = grass.instance_gpu_bytes.get();
            let instance_bytes = bevy_grass::GrassSettings::INSTANCE_CAPACITY_BYTES;
            let max_bytes = bevy_grass::GrassSettings::MAX_INSTANCE_CAPACITY * instance_bytes;
            if !(2 * instance_bytes..=max_bytes).contains(&bytes) || bytes % instance_bytes != 0 {
                return Err(format!(
                    "terrain_grass.instance_gpu_bytes must be a multiple of {instance_bytes} from {} to {max_bytes}",
                    2 * instance_bytes,
                ).into());
            }
        }
        if settings.startup_coverage && !terrain_flight_route {
            return Err("profiling.startup_coverage requires --terrain-flight-route".into());
        }
        if settings.flight_settled_startup_capture && !terrain_flight_route {
            return Err(
                "profiling.flight_settled_startup_capture requires --terrain-flight-route".into(),
            );
        }
        if settings.flight_settled_startup_capture && settings.startup_coverage {
            return Err(
                "profiling.flight_settled_startup_capture requires profiling.startup_coverage to be off"
                    .into(),
            );
        }
        if settings.gpu_frame_timing && !terrain_flight_route {
            return Err("profiling.gpu_frame_timing requires --terrain-flight-route".into());
        }
        if settings.atmosphere_diffuse_proof_row.is_some()
            && (!terrain_flight_route || !settings.atmosphere_environment_reuse)
        {
            return Err("profiling.atmosphere_diffuse_proof_row requires --terrain-flight-route and atmosphere_environment_reuse for source provenance".into());
        }
        if settings.lighting_allocator && !settings.gpu_pass_rows {
            return Err("profiling.lighting_allocator requires profiling.gpu_pass_rows".into());
        }
        if settings.gpu_pass_rows && !settings.gpu_frame_timing {
            return Err("profiling.gpu_pass_rows requires profiling.gpu_frame_timing".into());
        }
        if let Some(index) = settings.shadow_mask_bypass_cascade {
            let count = settings
                .exterior_view
                .shadows
                .map_or(2, |s| s.cascade_count);
            if !settings.shadow_cascade_diagnostics || index as usize >= count {
                return Err(format!(
                    "profiling.shadow_mask_bypass_cascade requires shadow_cascade_diagnostics and a cascade index below {count}"
                ).into());
            }
        }
        if settings.shadow_cascade_diagnostics && !settings.gpu_frame_timing {
            return Err(
                "profiling.shadow_cascade_diagnostics requires profiling.gpu_frame_timing".into(),
            );
        }
        if settings.camera_geometry_workload && !settings.gpu_frame_timing {
            return Err("profiling.camera_geometry_workload requires gpu_frame_timing".into());
        }
        if settings.c3_reuse_diagnostics && !settings.shadow_cascade_diagnostics {
            return Err(
                "profiling.c3_reuse_diagnostics requires shadow_cascade_diagnostics".into(),
            );
        }
        if settings.flight_first_turn_only && !settings.gpu_frame_timing {
            return Err("profiling.flight_first_turn_only requires gpu_frame_timing".into());
        }
        if settings.tracy && !cfg!(feature = "tracy") {
            return Err("Tracy profiling requires a viewer built with `cargo build --locked -p mundus-viewer --features tracy`".into());
        }
        if let Some(policy) = &settings.main_forest_distance_lod {
            if policy.category.trim().is_empty()
                || !policy.lod1_distance_m.is_finite()
                || !policy.lod2_distance_m.is_finite()
                || policy.lod1_distance_m <= 0.0
                || policy.lod2_distance_m <= policy.lod1_distance_m
            {
                return Err("main_forest_distance_lod requires a category and increasing finite positive distances".into());
            }
            if !settings.static_mesh_batch_spatial_lod
                || !settings.main_spatial_middle_lod
                || !settings.main_spatial_visual_projection
                || !settings.static_mesh_batch
            {
                return Err(
                    "main_forest_distance_lod requires main spatial LODs and static mesh batching"
                        .into(),
                );
            }
        }
        Ok(settings)
    }
}

pub fn parse_resolution(value: &str) -> Result<Resolution, Box<dyn Error>> {
    let (width, height) = value
        .split_once('x')
        .ok_or("--resolution expects WxH in pixels")?;
    Ok([width.parse()?, height.parse()?])
}

// A property can be omitted, but an explicit null is not a value of the field's type.
fn specified<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn optional_object<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    object(deserializer).map(Some)
}

// Serde's derived struct deserializers also accept positional arrays.
fn object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Object<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Object(PhantomData))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::parse_args;
    use std::ffi::OsString;

    #[test]
    fn planar_lod_policy_uses_world_record_unless_viewer_overrides_it() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("settings");
        fs::create_dir(&directory).unwrap();
        let vfs = mundus_vfs::Vfs::new(vec![mundus_vfs::Mount::loose(temp.path()).unwrap()]);
        let mut water = ExteriorWater {
            planar_height_meters: Some(0.),
            ..Default::default()
        };
        water.resolve_planar_mesh_lods(&vfs).unwrap();
        assert_eq!(water.planar_mesh_lods, None);
        let record = directory.join("planar-mesh-lods.json");
        fs::write(&record, br#"{"enabled":true}"#).unwrap();
        water.resolve_planar_mesh_lods(&vfs).unwrap();
        assert_eq!(
            water.planar_mesh_lods,
            Some(PlanarMeshLodSettings {
                enabled: true,
                receipts: false
            })
        );
        fs::write(&record, br#"{"unknown":true}"#).unwrap();
        let control = PlanarMeshLodSettings {
            enabled: false,
            receipts: true,
        };
        water.planar_mesh_lods = Some(control);
        water.resolve_planar_mesh_lods(&vfs).unwrap();
        assert_eq!(water.planar_mesh_lods, Some(control));
        water.planar_mesh_lods = None;
        assert!(water.resolve_planar_mesh_lods(&vfs).is_err());
    }

    #[test]
    fn local_spot_shadows_are_opt_in_and_allow_zero_depth_only() {
        let resolve = |json: &[u8]| {
            Overrides::from_json(json)
                .unwrap()
                .resolve(None, false, false)
        };
        assert!(resolve(br#"{}"#).unwrap().local_spot_shadows.is_none());
        let zero_depth = br#"{"local_spot_shadows":{
            "active_depth_bytes":0,"selection_budget_us":100,"minimum_residency_ms":0,
            "priority_margin":0.15}}"#;
        let policy = resolve(zero_depth).unwrap().local_spot_shadows.unwrap();
        assert_eq!(policy.active_depth_bytes, 0);
        assert_eq!(policy.fade_ms, 0);
        assert!(!policy.receipts);
        let no_work = br#"{"local_spot_shadows":{
            "active_depth_bytes":0,"selection_budget_us":0,"minimum_residency_ms":0,
            "priority_margin":0.15}}"#;
        assert!(Overrides::from_json(no_work).is_err());
        let invalid_margin = br#"{"local_spot_shadows":{
            "active_depth_bytes":0,"selection_budget_us":100,"minimum_residency_ms":0,
            "priority_margin":1.5}}"#;
        assert!(resolve(invalid_margin).is_err());
    }

    #[test]
    fn stable_aerial_rays_are_an_independent_opt_in() {
        let resolve = |json| Overrides::from_json(json)?.resolve(None, false, false);
        let defaults = resolve(b"{}".as_slice()).unwrap();
        assert!(!defaults.atmosphere_stable_aerial_rays);
        let stable = resolve(br#"{"atmosphere_stable_aerial_rays":true}"#).unwrap();
        assert!(stable.atmosphere_stable_aerial_rays);
        assert!(!stable.atmosphere_lut_reuse);
        assert!(resolve(br#"{"atmosphere_stable_aerial_rays":null}"#).is_err());
    }

    #[test]
    fn lighting_is_opt_in_and_rejects_invalid_values() {
        let resolve = |json: &[u8]| Overrides::from_json(json)?.resolve(None, false, false);
        for json in [
            b"{}".as_slice(),
            br#"{"lighting":{"ambient_occlusion":{},"contact_shadows":{}}}"#,
        ] {
            let lighting = resolve(json).unwrap().lighting;
            assert!(!lighting.ambient_occlusion.enabled);
            assert_eq!(
                lighting.ambient_occlusion.resolution,
                lighting::AmbientOcclusionResolution::Full,
            );
            assert!(!lighting.contact_shadows.enabled);
        }
        for json in [
            r#"{"lighting":null}"#,
            r#"{"lighting":{"ambient_occlusion":[]}}"#,
            r#"{"lighting":{"ambient_occlusion":{"enabled":null}}}"#,
            r#"{"lighting":{"ambient_occlusion":{"quality":"custom"}}}"#,
            r#"{"lighting":{"ambient_occlusion":{"resolution":"quarter"}}}"#,
            r#"{"lighting":{"ambient_occlusion":{"radius_meters":0}}}"#,
            r#"{"lighting":{"ambient_occlusion":{"thickness_meters":-1}}}"#,
            r#"{"lighting":{"contact_shadows":null}}"#,
            r#"{"lighting":{"contact_shadows":{"length_meters":3}}}"#,
            r#"{"lighting":{"contact_shadows":{"linear_steps":1}}}"#,
            r#"{"lighting":{"contact_shadows":{"linear_steps":65}}}"#,
            r#"{"lighting":{"contact_shadows":{"thickness_meters":0}}}"#,
        ] {
            assert!(resolve(json.as_bytes()).is_err(), "{json}");
        }
    }

    #[test]
    fn volumetric_fog_accepts_a_bounded_medium() {
        let resolve =
            |json: &str| Overrides::from_json(json.as_bytes())?.resolve(None, false, false);
        assert!(!resolve("{}").unwrap().lighting.volumetric_fog.enabled);
        let fog = resolve(
            r#"{"lighting":{"volumetric_fog":{"enabled":true,"steps":12,"distance_meters":180,"extinction_per_meter":0.003,"scattering_albedo":0.8,"anisotropy":0.35}}}"#,
        )
        .unwrap()
        .lighting
        .volumetric_fog;
        assert!(fog.enabled);
        assert_eq!(fog.resolution, lighting::VolumetricFogResolution::Full);
        assert_eq!((fog.steps, fog.distance_meters), (12, 180.0));
        assert_eq!(
            (
                fog.extinction_per_meter,
                fog.scattering_albedo,
                fog.anisotropy
            ),
            (0.003, 0.8, 0.35)
        );
        for invalid in [
            "null",
            "[]",
            r#"{"steps":0}"#,
            r#"{"steps":65}"#,
            r#"{"resolution":"eighth"}"#,
            r#"{"resolution":"full","transparent_water":true}"#,
            r#"{"local_light_budget":2}"#,
            r#"{"distance_meters":0}"#,
            r#"{"extinction_per_meter":-0.5}"#,
            r#"{"scattering_albedo":1.01}"#,
            r#"{"anisotropy":1}"#,
        ] {
            let json = format!(r#"{{"lighting":{{"volumetric_fog":{invalid}}}}}"#);
            assert!(resolve(&json).is_err(), "{invalid}");
        }
        assert_eq!(
            resolve(r#"{"lighting":{"volumetric_fog":{"resolution":"half"}}}"#)
                .unwrap()
                .lighting
                .volumetric_fog
                .resolution,
            lighting::VolumetricFogResolution::Half,
        );
        let quarter = resolve(
            r#"{"lighting":{"volumetric_fog":{"resolution":"quarter","transparent_water":true}}}"#,
        )
        .unwrap()
        .lighting
        .volumetric_fog;
        assert_eq!(
            quarter.resolution,
            lighting::VolumetricFogResolution::Quarter
        );
        assert!(quarter.transparent_water);
    }

    #[test]
    fn ray_irradiance_is_opt_in_and_validates_its_budgets() {
        let resolve = |bytes: &[u8]| {
            Overrides::from_json(bytes)
                .unwrap()
                .resolve(None, false, false)
        };
        assert!(resolve(b"{}").unwrap().ray_irradiance.is_none());
        assert!(
            resolve(br#"{"ray_irradiance":{}}"#)
                .unwrap()
                .ray_irradiance
                .is_some()
        );
        assert!(resolve(br#"{"ray_irradiance":{"gpu_budget_us":0}}"#).is_err());
        assert!(resolve(br#"{"ray_irradiance":{"geometry_bytes":100}}"#).is_err());
        assert!(Overrides::from_json(br#"{"ray_irradiance":null}"#).is_err());
    }

    #[test]
    fn dlaa_requires_an_explicit_request_and_a_native_build() {
        let resolve = |json: &[u8]| Overrides::from_json(json)?.resolve(None, false, false);
        assert!(!resolve(br#"{}"#).unwrap().dlaa);
        assert!(!resolve(br#"{"dlaa":false}"#).unwrap().dlaa);
        let requested = resolve(br#"{"dlaa":true}"#);
        if cfg!(feature = "dlaa") {
            assert!(requested.unwrap().dlaa);
        } else {
            assert!(
                requested
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("--features dlaa")
            );
        }
    }

    #[test]
    fn terrain_coarse_jobs_default_to_one_and_are_bounded() {
        let resolve = |json: &[u8]| {
            Overrides::from_json(json)
                .unwrap()
                .resolve(None, false, false)
        };
        assert!(!resolve(br#"{}"#).unwrap().terrain_publish_before_motion);
        assert!(
            resolve(br#"{"terrain_publish_before_motion":true}"#)
                .unwrap()
                .terrain_publish_before_motion
        );
        assert_eq!(resolve(br#"{}"#).unwrap().terrain_coarse_jobs, 1);
        assert_eq!(
            resolve(br#"{"terrain_coarse_jobs":4}"#)
                .unwrap()
                .terrain_coarse_jobs,
            4
        );
        assert!(resolve(br#"{"terrain_coarse_jobs":0}"#).is_err());
        assert!(resolve(br#"{"terrain_coarse_jobs":5}"#).is_err());
    }

    fn resolve_args(args: impl Iterator<Item = OsString>) -> Settings {
        let options = parse_args(args).unwrap().unwrap();
        options
            .overrides
            .resolve(
                options.config_path.as_deref(),
                options.edit_evidence.is_some(),
                options.flight_evidence.is_some(),
            )
            .unwrap()
    }

    #[test]
    fn c3_terrain_omission_policy_defaults_off_and_follows_vfs_mount_precedence() {
        use mundus_vfs::{Mount, Vfs, publish};

        assert!(!c3_terrain_omission_enabled(&Vfs::new(vec![]), None).unwrap());
        let work = tempfile::tempdir().unwrap();
        let base = work.path().join("base");
        let overlay = work.path().join("overlay");
        fs::create_dir_all(base.join("settings")).unwrap();
        fs::create_dir_all(overlay.join("settings")).unwrap();
        fs::write(
            base.join(C3_TERRAIN_OMISSION_POLICY),
            br#"{"version":1,"enabled":false}"#,
        )
        .unwrap();
        fs::write(
            overlay.join(C3_TERRAIN_OMISSION_POLICY),
            br#"{"version":1,"enabled":true}"#,
        )
        .unwrap();
        let base = Mount::loose(&base).unwrap();
        let overlay = Mount::loose(&overlay).unwrap();
        assert!(c3_terrain_omission_enabled(&Vfs::new(vec![overlay.clone()]), None).unwrap());
        let pack = work.path().join("pack");
        publish(&Vfs::new(vec![overlay]), &pack).unwrap();
        let packed = Mount::packed(&pack).unwrap();
        assert!(
            c3_terrain_omission_enabled(&Vfs::new(vec![base.clone(), packed.clone()]), None)
                .unwrap()
        );
        assert!(!c3_terrain_omission_enabled(&Vfs::new(vec![packed, base]), None).unwrap());
    }

    #[test]
    fn c3_terrain_omission_probe_mount_preserves_world_input_stamp() {
        use mundus_vfs::{Mount, Vfs, publish};

        let work = tempfile::tempdir().unwrap();
        let world_source = work.path().join("world-source");
        let settings_source = work.path().join("policy-source");
        fs::create_dir_all(&world_source).unwrap();
        fs::create_dir_all(settings_source.join("settings")).unwrap();
        fs::write(world_source.join("terrain-input"), b"current terrain").unwrap();
        fs::write(
            settings_source.join(C3_TERRAIN_OMISSION_POLICY),
            br#"{"version":1,"enabled":true}"#,
        )
        .unwrap();
        let world_pack = work.path().join("world-pack");
        let probe_pack = work.path().join("policy-pack");
        publish(
            &Vfs::new(vec![Mount::loose(&world_source).unwrap()]),
            &world_pack,
        )
        .unwrap();
        publish(
            &Vfs::new(vec![Mount::loose(&settings_source).unwrap()]),
            &probe_pack,
        )
        .unwrap();

        let world = Vfs::new(vec![Mount::packed(&world_pack).unwrap()]);
        let stamp = world.packed_input_digest("sun-horizon/").unwrap();
        assert!(!c3_terrain_omission_enabled(&world, None).unwrap());
        assert!(c3_terrain_omission_enabled(&world, Some(&probe_pack)).unwrap());
        assert_eq!(world.packed_input_digest("sun-horizon/"), Some(stamp));
        assert_eq!(world.read("terrain-input").unwrap(), b"current terrain");
        assert!(c3_terrain_omission_enabled(&world, Some(&world_pack)).is_err());
    }

    #[test]
    fn c3_terrain_omission_policy_requires_current_version_and_explicit_enable() {
        let source = tempfile::tempdir().unwrap();
        fs::create_dir_all(source.path().join("settings")).unwrap();
        let vfs = mundus_vfs::Vfs::new(vec![mundus_vfs::Mount::loose(source.path()).unwrap()]);
        for invalid in [
            r#"{"version":0,"enabled":true}"#,
            r#"{"version":2,"enabled":true}"#,
            r#"{"version":1}"#,
            r#"{"enabled":true}"#,
            r#"{"version":1,"enabled":"true"}"#,
            r#"{"version":1,"enabled":true,"observer_us":2000}"#,
            r#"[1,true]"#,
            r#"{"version":1,"enabled":true} null"#,
        ] {
            fs::write(source.path().join(C3_TERRAIN_OMISSION_POLICY), invalid).unwrap();
            assert!(
                c3_terrain_omission_enabled(&vfs, None).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn static_shadow_lod_requires_explicit_ids_and_positive_error() {
        let parse = |json: &str| -> Result<_, Box<dyn Error>> {
            Ok(Overrides::from_json(json.as_bytes())?
                .resolve(None, false, false)?
                .static_shadow_lod)
        };
        assert!(parse("{}").unwrap().is_none());
        let policy =
            parse(r#"{"static_shadow_lod":{"mesh_ids":["foliage"],"max_error_texels":0.5}}"#)
                .unwrap()
                .unwrap();
        assert_eq!(policy.mesh_ids, ["foliage"]);
        assert!(parse(r#"{"static_shadow_lod":{"category":"forest-tree","max_error_texels":0.5,"independent_resident_lods":true}}"#)
            .unwrap().unwrap().independent_resident_lods);
        assert!(parse(r#"{"static_shadow_lod":{"category":"forest-tree","mesh_ids":["foliage"],"max_error_texels":0.5}}"#).is_err());
        assert_eq!(policy.max_error_texels, 0.5);
        let coarse = parse(
            r#"{"static_shadow_lod":{"category":"forest-tree","max_error_texels":0.5,"c3_max_error_texels":2.5}}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(coarse.error_texels(2), policy.error_texels(2));
        assert_eq!(coarse.error_texels(3), 2.5);
        assert_eq!(coarse.far_opaque_error_texels, None);
        let opaque = parse(
            r#"{"static_shadow_lod":{"max_error_texels":1.0,"far_opaque_error_texels":0.5}}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(opaque.far_opaque_error_texels, Some(0.5));
        assert!(
            parse(r#"{"static_shadow_lod":{"max_error_texels":1.0,"far_opaque_error_texels":0}}"#)
                .is_err()
        );
        assert!(
            parse(r#"{"static_shadow_lod":{"category":"forest-tree","max_error_texels":0.5,"c3_max_error_texels":0}}"#)
                .is_err()
        );
        assert!(!policy.primary_c3_lod_before_queue);
        assert!(!policy.far_cascade_lods);
        assert!(
            parse(r#"{"static_shadow_lod":{"mesh_ids":["foliage"],"max_error_texels":0.5,"far_cascade_lods":true}}"#)
                .unwrap()
                .unwrap()
                .far_cascade_lods
        );
        assert!(!policy.prefetch);
        assert!(
            serde_json::from_str::<Overrides>(r#"{"mesh_retained_detail_bytes":2097152}"#).is_err()
        );
        assert!(!policy.retain_ready_tiers);
        assert!(policy.paired_mask_indices.is_none());
        assert!(policy.paired_mask_c2_mesh_ids.is_empty());
        assert!(policy.paired_mask_c3_mesh_ids.is_empty());
        assert!(policy.paired_mask_mirror_c3_mesh_ids.is_empty());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak","spruce"],"max_error_texels":0.5,"paired_mask_c2_mesh_ids":["oak","spruce"]}}"#).is_ok());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak","spruce","birch","alder","fir","snag"],"max_error_texels":0.5,"paired_mask_c2_mesh_ids":["oak","spruce","birch","alder","fir","snag"]}}"#).is_ok());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak"],"max_error_texels":0.5,"paired_mask_c2_mesh_ids":["oak","oak"]}}"#).is_err());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak"],"max_error_texels":0.5,"paired_mask_c2_mesh_ids":["spruce"]}}"#).is_err());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak","spruce","fir"],"max_error_texels":0.5,"paired_mask_c2_mesh_ids":["oak"],"paired_mask_c3_mesh_ids":["oak","spruce","fir"]}}"#).is_ok());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak"],"max_error_texels":0.5,"paired_mask_c3_mesh_ids":["oak","oak"]}}"#).is_err());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak"],"max_error_texels":0.5,"paired_mask_c3_mesh_ids":["spruce"]}}"#).is_err());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak","spruce"],"max_error_texels":0.5,"paired_mask_mirror_c3_mesh_ids":["oak","spruce"]}}"#).is_ok());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak"],"max_error_texels":0.5,"paired_mask_mirror_c3_mesh_ids":["oak","oak"]}}"#).is_err());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak"],"max_error_texels":0.5,"paired_mask_mirror_c3_mesh_ids":["spruce"]}}"#).is_err());
        assert!(!policy.paired_mask_pipeline_at_draw);
        assert!(policy.cooked_upload.is_none());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak"],"max_error_texels":0.5,"paired_mask_pipeline_at_draw":true}}"#).is_err());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak"],"max_error_texels":0.5,"paired_mask_indices":{"mesh_id":"oak","level":1},"paired_mask_pipeline_at_draw":true}}"#).unwrap().unwrap().paired_mask_pipeline_at_draw);
        assert_eq!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak"],"max_error_texels":0.5,"paired_mask_indices":{"mesh_id":"oak","level":2}}}"#).unwrap().unwrap().paired_mask_indices.unwrap().level,2);
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["oak"],"max_error_texels":0.5,"paired_mask_indices":{"mesh_id":"other","level":2}}}"#).is_err());
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["foliage"],"max_error_texels":0.5,"retain_ready_tiers":true}}"#).unwrap().unwrap().retain_ready_tiers);
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["foliage"],"max_error_texels":0.5,"prefetch":true}}"#).unwrap().unwrap().prefetch);
        assert!(parse(r#"{"static_shadow_lod":{"mesh_ids":["foliage"],"max_error_texels":0.5,"prefetch_gpu_bytes":131072}}"#).is_err());
        for (ids, budget) in [
            ("[]", "1"),
            (r#"[""]"#, "1"),
            (r#"["a","a"]"#, "1"),
            (r#"["a"]"#, "0"),
            (r#"["a"]"#, "-1"),
            (r#"["a"]"#, "1e100"),
        ] {
            assert!(
                parse(&format!(
                    r#"{{"static_shadow_lod":{{"mesh_ids":{ids},"max_error_texels":{budget}}}}}"#
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn terrain_detail_radius_defaults_to_legacy_and_accepts_finite_meters() {
        let parse = |json: &str| -> Result<f32, Box<dyn Error>> {
            Ok(Overrides::from_json(json.as_bytes())?
                .resolve(None, false, false)?
                .terrain_detail_radius_meters)
        };
        assert_eq!(parse("{}").unwrap(), 6.5);
        for meters in [0., 112., 1024.] {
            assert_eq!(
                parse(&format!(r#"{{"terrain_detail_radius_meters":{meters}}}"#)).unwrap(),
                meters
            );
        }
        for value in ["-1", "1024.5", "1e100", "null"] {
            assert!(parse(&format!(r#"{{"terrain_detail_radius_meters":{value}}}"#)).is_err());
        }
    }

    #[test]
    fn mesh_schedule_budget_accepts_only_positive_microseconds() {
        let parse = |json: &[u8]| -> Result<_, Box<dyn Error>> {
            Ok(Overrides::from_json(json)?
                .resolve(None, false, false)?
                .mesh_schedule_budget_us
                .get())
        };
        assert_eq!(parse(b"{}").unwrap(), 1_000);
        assert_eq!(parse(br#"{"mesh_schedule_budget_us":27}"#).unwrap(), 27);
        for value in ["0", "-1", "1.5", "null"] {
            assert!(parse(format!(r#"{{"mesh_schedule_budget_us":{value}}}"#).as_bytes()).is_err());
        }
    }

    #[test]
    fn placement_page_apply_budget_defaults_to_500_microseconds() {
        let parse = |json: &str| -> Result<u64, Box<dyn Error>> {
            Ok(Overrides::from_json(json.as_bytes())?
                .resolve(None, false, false)?
                .placement_page_apply_budget_us
                .get())
        };
        assert_eq!(parse("{}").unwrap(), 500);
        assert_eq!(
            parse(r#"{"placement_page_apply_budget_us":750}"#).unwrap(),
            750
        );
        for value in ["0", "-1", "1.5", "null"] {
            assert!(parse(&format!(r#"{{"placement_page_apply_budget_us":{value}}}"#)).is_err());
        }
    }

    #[test]
    fn placement_page_reader_settings_bound_parallelism_and_payload() {
        let parse = |json: &str| -> Result<(usize, u64), Box<dyn Error>> {
            let settings = Overrides::from_json(json.as_bytes())?.resolve(None, false, false)?;
            Ok((
                settings.placement_page_jobs,
                settings.placement_page_read_bytes.get(),
            ))
        };
        assert_eq!(parse("{}").unwrap(), (8, 4 * 1024 * 1024));
        assert_eq!(
            parse(r#"{"placement_page_jobs":3,"placement_page_read_bytes":32000}"#).unwrap(),
            (3, 32000)
        );
        for config in [
            r#"{"placement_page_jobs":0}"#,
            r#"{"placement_page_jobs":33}"#,
            r#"{"placement_page_read_bytes":0}"#,
            r#"{"placement_page_read_bytes":null}"#,
        ] {
            assert!(parse(config).is_err(), "{config}");
        }
    }

    #[test]
    fn terrain_residency_budget_and_overview_timeout_require_positive_integers() {
        let parse = |json: &str| -> Result<[u64; 2], Box<dyn Error>> {
            let settings = Overrides::from_json(json.as_bytes())?.resolve(None, false, false)?;
            Ok([
                settings.terrain_residency_budget_us.get(),
                settings.terrain_overview_stall_timeout_ms.get(),
            ])
        };
        assert_eq!(parse("{}").unwrap(), [1_000, 200]);
        assert_eq!(
            parse(r#"{"terrain_residency_budget_us":1,"terrain_overview_stall_timeout_ms":350}"#)
                .unwrap(),
            [1, 350]
        );
        for key in [
            "terrain_residency_budget_us",
            "terrain_overview_stall_timeout_ms",
        ] {
            for value in ["0", "-1", "1.5", "null"] {
                assert!(parse(&format!(r#"{{"{key}":{value}}}"#)).is_err());
            }
        }
    }

    #[test]
    fn terrain_edit_capture_budget_defaults_to_one_millisecond_and_requires_positive_micros() {
        let parse = |json: &str| -> Result<NonZeroU64, Box<dyn Error>> {
            Ok(Overrides::from_json(json.as_bytes())?
                .resolve(None, false, false)?
                .terrain_edit_capture_budget_us)
        };
        assert_eq!(parse("{}").unwrap().get(), 1_000);
        for value in [1, 2_500] {
            assert_eq!(
                parse(&format!(r#"{{"terrain_edit_capture_budget_us":{value}}}"#))
                    .unwrap()
                    .get(),
                value
            );
        }
        for value in ["0", "-1", "1.5", "1e100", "null"] {
            assert!(parse(&format!(r#"{{"terrain_edit_capture_budget_us":{value}}}"#)).is_err());
        }
    }

    #[test]
    fn exterior_cadence_is_opt_in_and_rejects_invalid_history_limits() {
        let settings = |exterior_shadows: serde_json::Value| {
            let json = serde_json::json!({ "exterior_shadows": exterior_shadows });
            Overrides::from_json(json.to_string().as_bytes())?.resolve(None, false, false)
        };
        assert!(
            settings(serde_json::json!({}))
                .unwrap()
                .exterior_view
                .shadows
                .unwrap()
                .cadence
                .is_none()
        );
        let policy = serde_json::json!({
            "c2_interval": 1, "c3_interval": 4, "max_age_seconds": 0.1,
            "max_sun_error_texels": 0.5, "guard_texels": 16.0
        });
        let shadows = settings(serde_json::json!({ "cascade_count": 4, "cadence": policy }))
            .unwrap()
            .exterior_view
            .shadows
            .unwrap();
        let cadence = bevy::pbr::DirectionalCascadeCadence::from(shadows.cadence.unwrap());
        assert_eq!(
            (cadence.c2_interval.get(), cadence.c3_interval.get()),
            (1, 4)
        );
        assert!(settings(serde_json::json!({ "cascade_count": 2, "cadence": policy })).is_err());
        for field in [
            "c2_interval",
            "c3_interval",
            "max_age_seconds",
            "max_sun_error_texels",
            "guard_texels",
        ] {
            let mut invalid = policy.clone();
            invalid[field] = 0.into();
            assert!(
                settings(serde_json::json!({ "cascade_count": 4, "cadence": invalid })).is_err()
            );
        }
    }

    #[test]
    fn exterior_settings_are_opt_in_and_validate_perspective_and_palette() {
        let parse = |json: &[u8]| -> Result<Settings, Box<dyn Error>> {
            Overrides::from_json(json)?.resolve(None, false, false)
        };
        let legacy = parse(b"{}").unwrap();
        assert!(legacy.exterior_view.camera_far_meters.is_none());
        assert!(legacy.exterior_view.atmosphere.is_none());
        assert!(legacy.exterior_view.water.is_none());
        assert!(legacy.exterior_view.shadows.is_none());
        assert!(legacy.terrain_colors.is_empty());
        assert!(legacy.terrain_grass.is_none());

        let scenic = parse(
            br#"{
            "camera_far_meters": 4500.0,
            "exterior_atmosphere": {},
            "exterior_water": {"roughness": 0.3, "screen_reflections": true, "planar_height_meters": 0.0,
                "planar_mesh_lods":{"enabled":true}, "screen_history":{"max_bytes":8388608,"max_gpu_us":1500,"estimated_ns_per_pixel":4}},
            "exterior_shadows": {"cascade_count": 1, "first_cascade_far_meters": 50.0},
            "terrain_colors": {"0": [0.31, 0.43, 0.22], "5": [0.41, 0.42, 0.40]},
            "terrain_grass": {"radius_meters": 108.0, "density_scale": 0.8}
        }"#,
        )
        .unwrap();
        assert_eq!(scenic.exterior_view.camera_far_meters, Some(4500.0));
        assert_eq!(
            scenic.exterior_view.atmosphere.unwrap().exposure_ev100,
            13.0
        );
        assert_eq!(scenic.terrain_colors[&0], [0.31, 0.43, 0.22]);
        assert_eq!(scenic.terrain_colors[&5], [0.41, 0.42, 0.40]);
        let grass = scenic.terrain_grass.unwrap();
        assert_eq!(grass.radius_meters, Some(108.0));
        assert_eq!(grass.density_scale, 0.8);
        assert_eq!(grass.instance_gpu_bytes.get(), 24_000_000);
        let water = scenic.exterior_view.water.unwrap();
        assert_eq!(water.roughness, 0.3);
        assert!(water.screen_reflections);
        assert_eq!(water.screen_history.unwrap().estimated_ns_per_pixel, 4);
        assert_eq!(water.planar_height_meters, Some(0.));
        assert_eq!(
            water.planar_mesh_lods,
            Some(PlanarMeshLodSettings {
                enabled: true,
                receipts: false
            })
        );
        let shadows = scenic.exterior_view.shadows.unwrap();
        assert_eq!(shadows.cascade_count, 1);
        assert_eq!(shadows.first_cascade_far_meters, 50.0);
        let default_shadows = parse(br#"{"exterior_shadows":{}}"#)
            .unwrap()
            .exterior_view
            .shadows
            .unwrap();
        assert_eq!(
            default_shadows.cascade_count,
            bevy::pbr::MAX_CASCADES_PER_LIGHT
        );
        assert_eq!(default_shadows.first_cascade_far_meters, 40.0);

        for invalid in [
            r#"{"camera_far_meters":0.08}"#,
            r#"{"camera_far_meters":null}"#,
            r#"{"camera_far_meters":1e50}"#,
            r#"{"exterior_atmosphere":null}"#,
            r#"{"exterior_atmosphere":[]}"#,
            r#"{"exterior_atmosphere":{"exposure_ev100":1000.0}}"#,
            r#"{"exterior_water":null}"#,
            r#"{"exterior_water":{"ripple_slope":0.2}}"#,
            r#"{"exterior_water":{"planar_mesh_lods":{"enabled":true}}}"#,
            r#"{"exterior_water":{"planar_mesh_lods":null}}"#,
            r#"{"exterior_water":{"roughness":1.1}}"#,
            r#"{"exterior_atmosphere":{},"exterior_water":{"screen_history":{"max_bytes":1024,"max_gpu_us":1,"estimated_ns_per_pixel":4}}}"#,
            r#"{"exterior_atmosphere":{},"exterior_water":{"screen_reflections":true,"screen_history":{"max_bytes":1024,"max_gpu_us":1,"estimated_ns_per_pixel":0}}}"#,
            r#"{"exterior_water":{"screen_reflections":true}}"#,
            r#"{"exterior_water":{"planar_height_meters":0.0}}"#,
            r#"{"exterior_water":{"planar_surface_shadows":true}}"#,
            r#"{"exterior_water":{"planar_shadow_retention":{"max_bytes":0,"max_copy_us":300,"estimated_copy_ns_per_kib":8}}}"#,
            r#"{"exterior_water":{"planar_shadow_retention":{"max_bytes":1024,"max_copy_us":300,"estimated_copy_ns_per_kib":8}}}"#,
            r#"{"exterior_water":{"planar_donor_bounds_us":0}}"#,
            r#"{"exterior_water":{"planar_donor_bounds_us":50}}"#,
            r#"{"exterior_shadows":null}"#,
            r#"{"exterior_shadows":{"cascade_count":0}}"#,
            r#"{"exterior_shadows":{"cascade_count":5}}"#,
            r#"{"exterior_shadows":{"first_cascade_far_meters":0}}"#,
            r#"{"terrain_colors":{"65536":[0,0,0]}}"#,
            r#"{"terrain_colors":{"1":[0,1.1,0]}}"#,
            r#"{"terrain_grass":null}"#,
            r#"{"terrain_grass":{"compact_tufts":true}}"#,
            r#"{"terrain_grass":{"radius_meters":null}}"#,
            r#"{"terrain_grass":{"radius_meters":0.1}}"#,
            r#"{"terrain_grass":{"radius_meters":1e80}}"#,
            r#"{"terrain_grass":{"density_scale":0}}"#,
            r#"{"terrain_grass":{"density_scale":1.1}}"#,
            r#"{"terrain_grass":{"instance_gpu_bytes":40}}"#,
            r#"{"terrain_grass":{"instance_gpu_bytes":81}}"#,
            r#"{"terrain_grass":{"instance_gpu_bytes":128000040}}"#,
        ] {
            assert!(parse(invalid.as_bytes()).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn settled_startup_capture_is_opt_in_and_separate_from_staged_coverage() {
        let on = || {
            Overrides::from_json(br#"{"profiling":{"flight_settled_startup_capture":true}}"#)
                .unwrap()
        };
        assert!(
            !Overrides::default()
                .resolve(None, false, true)
                .unwrap()
                .flight_settled_startup_capture
        );
        assert!(
            on().resolve(None, false, true)
                .unwrap()
                .flight_settled_startup_capture
        );
        assert!(on().resolve(None, false, false).is_err());
        let conflict = Overrides::from_json(
            br#"{"profiling":{"flight_settled_startup_capture":true,"startup_coverage":true}}"#,
        )
        .unwrap();
        assert!(conflict.resolve(None, false, true).is_err());
        assert!(
            Overrides::from_json(br#"{"profiling":{"flight_settled_startup_capture":null}}"#)
                .is_err()
        );
    }

    #[test]
    fn startup_coverage_is_an_explicit_flight_only_measurement() {
        let on = || Overrides::from_json(br#"{"profiling":{"startup_coverage":true}}"#).unwrap();
        assert!(
            !Overrides::default()
                .resolve(None, false, true)
                .unwrap()
                .startup_coverage
        );
        assert!(on().resolve(None, false, true).unwrap().startup_coverage);
        assert!(on().resolve(None, false, false).is_err());
        assert!(Overrides::from_json(br#"{"profiling":{"startup_coverage":null}}"#).is_err());
    }

    #[test]
    fn skin_install_budget_is_positive_and_pose_residency_can_be_zero() {
        let parse = |bytes: &[u8]| {
            Overrides::from_json(bytes)
                .unwrap()
                .resolve(None, false, false)
                .unwrap()
                .skin
        };
        assert_eq!(parse(b"{}").install_budget_us.get(), 1_000);
        let settings = parse(br#"{"skin":{"pose_bytes":0,"install_budget_us":1}}"#);
        assert_eq!(settings.pose_bytes, 0);
        assert_eq!(settings.install_budget_us.get(), 1);
        for json in [
            r#"{"skin":{"install_budget_us":0}}"#,
            r#"{"skin":{"install_budget_us":null}}"#,
            r#"{"skin":{"joints_per_update":256}}"#,
            r#"{"skin":{"pose_bytes":null}}"#,
        ] {
            assert!(Overrides::from_json(json.as_bytes()).is_err());
        }
    }

    #[test]
    fn atmosphere_environment_reuse_is_opt_in_without_profiling() {
        let resolve = |json: &[u8]| {
            Overrides::from_json(json)
                .unwrap()
                .resolve(None, false, false)
                .unwrap()
        };
        assert!(!resolve(b"{}").atmosphere_environment_reuse);
        assert!(resolve(br#"{"atmosphere_environment_reuse":true}"#).atmosphere_environment_reuse);
    }

    #[test]
    fn atmosphere_sh_selection_is_independent_of_profiling_and_exact_reuse() {
        let resolve = |json: &[u8]| {
            Overrides::from_json(json)
                .unwrap()
                .resolve(None, false, false)
                .unwrap()
        };
        assert_eq!(
            resolve(b"{}").atmosphere_diffuse_filter,
            AtmosphereDiffuseFilter::Cosine
        );
        let settings = resolve(br#"{"atmosphere_diffuse_filter":"sh2"}"#);
        assert_eq!(
            settings.atmosphere_diffuse_filter,
            AtmosphereDiffuseFilter::Sh2
        );
        assert!(!settings.atmosphere_environment_reuse);
        assert!(!settings.gpu_pass_rows);
        assert!(Overrides::from_json(br#"{"atmosphere_diffuse_filter":"sh3"}"#).is_err());
    }

    #[test]
    fn atmosphere_proof_requires_one_positive_flight_row_and_producer_tracking() {
        let cfg = br#"{"atmosphere_environment_reuse":true,"profiling":{"atmosphere_diffuse_proof_row":9}}"#;
        let options = || Overrides::from_json(cfg).unwrap();
        assert_eq!(
            options()
                .resolve(None, false, true)
                .unwrap()
                .atmosphere_diffuse_proof_row
                .unwrap()
                .get(),
            9
        );
        assert!(options().resolve(None, false, false).is_err());
        assert!(
            Overrides::from_json(br#"{"profiling":{"atmosphere_diffuse_proof_row":9}}"#)
                .unwrap()
                .resolve(None, false, true)
                .is_err()
        );
        assert!(
            Overrides::from_json(br#"{"profiling":{"atmosphere_diffuse_proof_row":0}}"#).is_err()
        );
    }

    #[test]
    fn raw_gpu_pass_rows_require_a_timed_flight_and_default_off() {
        let resolve = |json: &[u8], route| {
            Overrides::from_json(json)
                .unwrap()
                .resolve(None, false, route)
        };
        let on = br#"{"profiling":{"gpu_frame_timing":true,"gpu_pass_rows":true}}"#;
        assert!(resolve(on, true).unwrap().gpu_pass_rows);
        assert!(resolve(on, false).is_err());
        assert!(resolve(br#"{"profiling":{"gpu_pass_rows":true}}"#, true).is_err());
        assert!(
            !resolve(br#"{"profiling":{"gpu_frame_timing":true}}"#, true)
                .unwrap()
                .gpu_pass_rows
        );
    }

    #[test]
    fn camera_geometry_workload_requires_a_timed_flight_and_defaults_off() {
        let resolve = |json: &[u8], route| {
            Overrides::from_json(json)
                .unwrap()
                .resolve(None, false, route)
        };
        assert!(
            !resolve(br#"{"profiling":{"gpu_frame_timing":true}}"#, true)
                .unwrap()
                .camera_geometry_workload
        );
        let enabled = br#"{"profiling":{"gpu_frame_timing":true,"camera_geometry_workload":true}}"#;
        assert!(resolve(enabled, true).unwrap().camera_geometry_workload);
        assert!(resolve(enabled, false).is_err());
        assert!(resolve(br#"{"profiling":{"camera_geometry_workload":true}}"#, true).is_err());
    }

    #[test]
    fn lighting_allocator_is_an_explicit_timed_route_mode() {
        let resolve = |json: &[u8], route| {
            Overrides::from_json(json)
                .unwrap()
                .resolve(None, false, route)
        };
        assert!(!resolve(br#"{}"#, true).unwrap().lighting_allocator);
        assert!(resolve(br#"{"profiling":{"lighting_allocator":true}}"#, true).is_err());
        let enabled = br#"{"profiling":{"lighting_allocator":true,"gpu_pass_rows":true,"gpu_frame_timing":true}}"#;
        assert!(resolve(enabled, true).unwrap().lighting_allocator);
        assert!(resolve(enabled, false).is_err());
    }

    #[test]
    fn shadow_cascade_workload_requires_an_explicit_timed_flight() {
        let resolve = |json: &[u8], route| {
            Overrides::from_json(json)
                .unwrap()
                .resolve(None, false, route)
        };
        let timing = br#"{"profiling":{"gpu_frame_timing":true}}"#;
        let enabled =
            br#"{"profiling":{"gpu_frame_timing":true,"shadow_cascade_diagnostics":true}}"#;
        assert!(!resolve(timing, true).unwrap().shadow_cascade_diagnostics);
        assert!(resolve(enabled, true).unwrap().shadow_cascade_diagnostics);
        assert!(resolve(enabled, false).is_err());
        assert!(
            resolve(
                br#"{"profiling":{"shadow_cascade_diagnostics":true}}"#,
                true
            )
            .is_err()
        );
        assert!(
            Overrides::from_json(br#"{"profiling":{"shadow_cascade_diagnostics":null}}"#).is_err()
        );
    }

    #[test]
    fn gpu_frame_timing_requires_a_flight_route_and_defaults_off() {
        let on = || Overrides::from_json(br#"{"profiling":{"gpu_frame_timing":true}}"#).unwrap();
        assert!(
            !Overrides::default()
                .resolve(None, false, true)
                .unwrap()
                .gpu_frame_timing
        );
        assert!(on().resolve(None, false, true).unwrap().gpu_frame_timing);
        assert!(on().resolve(None, false, false).is_err());
        assert!(Overrides::from_json(br#"{"profiling":{"gpu_frame_timing":null}}"#).is_err());
    }

    #[test]
    fn c3_and_first_turn_profiling_are_separate_opt_ins() {
        let resolve = |json: &[u8]| {
            Overrides::from_json(json)
                .unwrap()
                .resolve(None, false, true)
        };
        let legacy = resolve(
            br#"{"profiling":{"gpu_frame_timing":true,"shadow_cascade_diagnostics":true}}"#,
        )
        .unwrap();
        assert!(!legacy.c3_reuse_diagnostics && !legacy.flight_first_turn_only);
        assert!(
            resolve(br#"{"profiling":{"gpu_frame_timing":true,"c3_reuse_diagnostics":true}}"#)
                .is_err()
        );
        assert!(resolve(br#"{"profiling":{"flight_first_turn_only":true}}"#).is_err());
        let capture=resolve(br#"{"profiling":{"gpu_frame_timing":true,"shadow_cascade_diagnostics":true,"c3_reuse_diagnostics":true,"flight_first_turn_only":true}}"#).unwrap();
        assert!(capture.c3_reuse_diagnostics && capture.flight_first_turn_only);
    }

    #[test]
    fn shadow_mask_bypass_requires_a_measured_flight_and_existing_cascade() {
        let parse = |index: &str, diagnostic, route| -> Result<Settings, Box<dyn Error>> {
            let json = format!(
                r#"{{"exterior_shadows":{{"cascade_count":4}},"profiling":{{"gpu_frame_timing":true,"shadow_cascade_diagnostics":{diagnostic},"shadow_mask_bypass_cascade":{index}}}}}"#
            );
            Overrides::from_json(json.as_bytes())?.resolve(None, false, route)
        };
        assert_eq!(
            parse("3", true, true).unwrap().shadow_mask_bypass_cascade,
            Some(3)
        );
        assert!(parse("3", false, true).is_err());
        assert!(parse("3", true, false).is_err());
        for invalid in ["4", "-1", "null", "1.5"] {
            assert!(parse(invalid, true, true).is_err());
        }
        assert!(
            Overrides::default()
                .resolve(None, false, false)
                .unwrap()
                .shadow_mask_bypass_cascade
                .is_none()
        );
    }

    #[test]
    fn cli_overrides_individual_fields_in_either_order() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("viewer settings.json");
        fs::write(
            &path,
            r#"{
                "static_mesh_batch": true,
                "static_mesh_batch_cell_meters": 256,
                "texture_read_ahead": false,
                "texture": {"read_bytes": 11},
                "mesh": {"read_bytes": 21},
                "terrain": {"gpu_bytes": 30},
                "terrain_overview": {"gpu_bytes": 12345, "read_bytes": 123},
                "window": {"resolution": [800, 450], "present_mode": "auto_no_vsync"},
                "load_delay_ms": 45
            }"#,
        )
        .unwrap();
        let config = [OsString::from("--config"), path.into_os_string()];
        let cli = [
            "--texture-read-bytes",
            "12",
            "--mesh-read-bytes",
            "22",
            "--terrain-read-bytes",
            "32",
            "--terrain-overview-gpu-bytes",
            "0",
            "--resolution",
            "1280x720",
            "--load-delay-ms",
            "0",
        ]
        .map(OsString::from);

        let file_only = resolve_args(config.clone().into_iter());
        assert!(!file_only.texture_read_ahead);
        assert!(file_only.static_mesh_batch);
        assert_eq!(file_only.static_mesh_batch_cell_meters.get(), 256);
        assert_eq!(file_only.resolution.physical_size().to_array(), [800, 450]);
        assert_eq!(file_only.resolution.scale_factor_override(), Some(1.0));
        assert_eq!(file_only.load_delay, Duration::from_millis(45));
        assert_eq!(file_only.texture.read_bytes, 11);
        assert_eq!(file_only.mesh.read_bytes, 21);
        assert_eq!(file_only.terrain.read_bytes, 16 << 20);

        for args in [[&config[..], &cli[..]], [&cli[..], &config[..]]] {
            let settings = resolve_args(args.into_iter().flatten().cloned());
            assert_eq!(settings.texture.read_bytes, 12);
            assert_eq!(settings.mesh.read_bytes, 22);
            assert_eq!(
                (settings.terrain.gpu_bytes, settings.terrain.read_bytes),
                (30, 32)
            );
            assert_eq!(settings.resolution.physical_size().to_array(), [1280, 720]);
            assert_eq!(
                (
                    settings.terrain_overview.gpu_bytes,
                    settings.terrain_overview.read_bytes
                ),
                (0, 123)
            );
            assert_eq!(settings.resolution.scale_factor_override(), Some(1.0));
            assert_eq!(settings.present_mode, PresentMode::AutoNoVsync);
            assert_eq!(settings.load_delay, Duration::ZERO);
            assert!(!settings.tracy);
        }
    }

    #[test]
    fn managed_streams_reject_local_gpu_budget_keys() {
        for owner in ["mesh", "texture"] {
            let obsolete = format!(r#"{{"{owner}": {{"gpu_bytes": 64}}}}"#);
            let error = serde_json::from_str::<Overrides>(&obsolete).err().unwrap();
            assert!(
                error.to_string().contains("unknown field `gpu_bytes`"),
                "{error}"
            );
        }
    }

    #[test]
    fn mesh_attachment_detail_defaults_to_placements_except_on_terrain_flights() {
        let flight = ["--terrain-flight-route", "out"].map(OsString::from);
        let lab = ["--route", "out"].map(OsString::from);
        assert_eq!(
            resolve_args(flight.clone().into_iter()).mesh_attachments,
            MeshAttachments::Summary
        );
        assert_eq!(
            resolve_args(lab.clone().into_iter()).mesh_attachments,
            MeshAttachments::Placements
        );
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("viewer.json");
        let config = [OsString::from("--config"), path.clone().into_os_string()];
        for (value, expected) in [
            ("placements", MeshAttachments::Placements),
            ("summary", MeshAttachments::Summary),
        ] {
            fs::write(
                &path,
                serde_json::json!({"profiling":{"mesh_attachments":value}}).to_string(),
            )
            .unwrap();
            for route in [flight.clone(), lab.clone()] {
                assert_eq!(
                    resolve_args(config.clone().into_iter().chain(route)).mesh_attachments,
                    expected
                );
            }
        }
        assert!(Overrides::from_json(br#"{"profiling":{"mesh_attachments":"all"}}"#).is_err());
        assert!(Overrides::from_json(br#"{"profiling":{"mesh_attachments":null}}"#).is_err());
    }

    #[test]
    fn omitted_fields_keep_previous_startup_defaults() {
        let settings = resolve_args(std::iter::empty());
        assert!(settings.texture_read_ahead);
        assert!(!settings.static_mesh_batch);
        assert!(!settings.static_mesh_batch_deferred);
        assert!(
            Overrides::from_json(br#"{"static_mesh_batch_deferred":true}"#)
                .unwrap()
                .resolve(None, false, false)
                .unwrap()
                .static_mesh_batch_deferred
        );
        assert_eq!(settings.static_mesh_batch_cell_meters.get(), 128);
        assert_eq!(
            (
                settings.terrain_overview.gpu_bytes,
                settings.terrain_overview.read_bytes
            ),
            (8 << 20, 1 << 20)
        );
        for budgets in [settings.texture, settings.mesh, settings.terrain] {
            assert_eq!(
                (budgets.gpu_bytes, budgets.read_bytes),
                (64 << 20, 16 << 20)
            );
        }
        assert_eq!(settings.resolution.physical_size().to_array(), [960, 600]);
        assert_eq!(settings.resolution.scale_factor_override(), None);
        assert_eq!(settings.present_mode, PresentMode::Fifo);
        assert_eq!(settings.load_delay, Duration::ZERO);
        assert!(!settings.tracy);

        let editor = resolve_args(
            ["--editor", "layer", "--terrain-edit-route", "output"]
                .into_iter()
                .map(OsString::from),
        );
        assert_eq!(editor.load_delay, Duration::from_millis(80));
    }

    #[test]
    fn example_config_is_valid() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/viewer.json");
        let settings =
            resolve_args([OsString::from("--config"), path.into_os_string()].into_iter());
        assert_eq!(settings.present_mode, PresentMode::AutoVsync);
        assert!(!settings.tracy);
    }

    #[test]
    fn shipped_streaming_profiles_use_current_config_fields() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for profile in [
            "config/viewer.json",
            "config/viewer-coastal-continental.json",
            "config/viewer-coastal-highlands.json",
            "config/viewer-exterior-stress.json",
            "docs/lighting/validation/gi/coastal-hdr.json",
        ] {
            let contents = fs::read(root.join(profile)).unwrap();
            if let Err(error) = serde_json::from_slice::<Overrides>(&contents) {
                panic!("{profile}: {error}");
            }
        }
    }

    #[cfg(feature = "tracy")]
    #[test]
    fn tracy_flag_enables_profiling_with_a_disabled_config() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("viewer.json");
        fs::write(&path, r#"{"profiling":{"tracy":false}}"#).unwrap();
        let config = [OsString::from("--config"), path.into_os_string()];
        assert!(!resolve_args(config.clone().into_iter()).tracy);
        assert!(resolve_args(config.into_iter().chain([OsString::from("--tracy")])).tracy);
    }
}
