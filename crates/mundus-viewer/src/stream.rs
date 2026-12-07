use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io,
    num::NonZeroU32,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use crate::environment;
use crate::texture::{SubjectBounds, TextureStream};
mod demand;
pub(crate) mod local_lights;
mod sun;
use crate::{
    ModelSlots, Pilot, SceneIndex,
    config::{
        DEFAULT_PLACEMENT_PAGE_APPLY_BUDGET_US, DEFAULT_STATIC_MESH_BATCH_CELL_METERS, ExteriorView,
    },
    editor::Editor,
    frame_budget::StreamingPhase,
    geometry::{
        ForestDistanceBands, MainDetailLod, MainVisualLods, MeshStream, MeshTraceReservations,
        StartupMeshSelection, Tier,
    },
    portal,
    render::Surface,
    transform,
};
#[cfg(test)]
use bevy::window::PrimaryWindow;
use bevy::{
    app::AppExit,
    asset::{StrongHandle, UntypedAssetId},
    camera::visibility::{NoAutoAabb, NoFrustumCulling, RenderLayers},
    ecs::system::SystemParam,
    light::{
        CascadeShadowConfig, DirectionalLightShadowMap, NotShadowCaster,
        directional_shadow_candidates::{DirectionalShadowView, DirectionalShadowWarmup},
    },
    material::OpaqueRendererMethod,
    mesh::MeshTag,
    pbr::{
        DirectionalShadowPipelineWarmups, ExtractedDirectionalLight, Lightmap, PendingShadowQueues,
        PreparedMaterial, PreprocessBindGroups, PreprocessPipelines, RenderMaterialInstances,
        RenderMeshInstances, Shadow, SpecializedMaterialPipelineCache,
        SpecializedShadowMaterialPipelineCache, StaticColorLod, StaticColorLods,
        StaticColorRequirement, StaticMeshInstanceBuffers, StaticMeshInstances, StaticMeshRowTags,
    },
    prelude::*,
    render::{
        MainWorld,
        batching::{NoAutomaticBatching, gpu_preprocessing::GpuPreprocessingSupport},
        camera::ViewPendingQueues,
        erased_render_asset::ErasedRenderAssets,
        mesh::RenderMesh,
        render_asset::RenderAssets,
        render_phase::{BinnedRenderPhase, ViewBinnedRenderPhases},
        render_resource::{CachedPipelineState, CachedRenderPipelineId, PipelineCache},
        renderer::RenderDevice,
        sync_world::{MainEntity, RenderEntity},
        view::{RenderShadowMapVisibleEntities, RenderVisibleEntitiesClass, RetainedViewEntity},
    },
    shader::ShaderCacheError,
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use bevy_water::water::material::StandardWaterMaterial;
pub(crate) use demand::{PlacementDemand, ViewPixels, update_placement_demand};
use forest_projection::ForestProjectionVisits;
use forest_source::ForestPageResidual;
use mundus_records::{PackageId, PlacementKey};
use mundus_vfs::Vfs;
use mundus_world::hlod::{HlodNode, donors::geometry::GroupPlacementBases};
use mundus_world::records_native::{NativeCatalog, TextureVersion};
use mundus_world::{
    BaseAlpha, BaseGeometry, LoadedAuthoringScene, Placement, PlacementPageId, PlacementPages,
    Primitive, SpaceScene, Sun, TextureFormat,
};
use spatial::{PlacementIndex, PlacementSubject, SubjectParts};
pub(crate) use sun::apply_sun_edits;

mod authoring;
#[cfg(test)]
pub(crate) use authoring::tests::{test_app as test_editor_app, until as wait_for_editor_stream};
mod batches;
mod binding;
mod deferred;
pub(crate) use deferred::DeferredReadiness;
mod draw_lod;
mod lod_materials;
mod motion_deadlines;
pub(crate) mod placement_lookup;
pub(crate) use lod_materials::lod_material_profile_ids;
use lod_materials::{MaterialLodDraw, MaterialProfile, MaterialProfileKey};
pub(crate) mod material_textures;
use material_textures::MaterialTextures;
mod records_materials;
pub(crate) use records_materials::apply_record_surfaces;
pub(crate) mod forest_projection;
pub(crate) mod forest_source;
mod placement_edit;
pub(crate) use placement_edit::PlacementExclusion;
mod packed_picking;
pub(crate) use packed_picking::TERRAIN_PICK_TAG;
mod selection_outline;
pub(crate) use selection_outline::OutlinePlacement;
#[cfg(test)]
pub(crate) mod placement_page_tests;
mod placement_pages;
pub(crate) use placement_pages::MissingPlacementPages;
pub(crate) use placement_pages::{CoverageIndex, RegionalStock, shadow_visibility};
pub(crate) mod ray_draws;
mod spatial;
use draw_lod::{DrawLodSelection, DrawLodTrace, ForestSingletonLods, SpatialDraw};
pub(crate) use placement_pages::{
    CertifiedPackedShadowDraw, CookedShadowLease, CookedShadowMember, CookedShadowPages,
    PackedShadowProofBudget, RayPageSet,
};
use placement_pages::{PageRoom, PageWork};

pub const ROOM_LAYERS: [usize; 2] = [1, 2];

fn terrain_preview_layer(room_layer: usize) -> usize {
    room_layer + ROOM_LAYERS.len()
}

type TerrainChanges = (
    u64,
    BTreeSet<[u32; 2]>,
    Vec<mundus_world::TerrainSampleChange>,
);
type PlacementEyes = (
    String,
    mundus_world::Pose,
    Option<(String, mundus_world::Pose)>,
);

struct PreparedPlacements {
    ray: Option<Arc<crate::rtgi::authored::Manifest>>,
    records: Vec<Placement>,
    index: PlacementIndex,
    pose_bytes: u128,
    /// Only weighted direct draws need translation-dependent local bounds.
    skinned_bounds: Vec<(usize, bevy::camera::primitives::Aabb)>,
}

impl PreparedPlacements {
    fn ray_placements(&self, slots: &ModelSlots) -> Box<[crate::rtgi::authored::Placed]> {
        use crate::rtgi::authored::Placed;
        self.records
            .iter()
            .enumerate()
            .map(|(ordinal, p)| {
                let [lo, hi] = self.index.placement_bounds(ordinal).world_bounds();
                Placed {
                    base: slots.bases[&p.base],
                    pose: p.pose,
                    bounds: Some(mundus_world::Bounds {
                        min: lo.to_array(),
                        max: hi.to_array(),
                    }),
                }
            })
            .collect()
    }

    fn new(
        records: Vec<Placement>,
        world: &mundus_world::NativeWorld,
        slots: &crate::ModelSlots,
        editor: bool,
    ) -> Result<Self, String> {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.worker.placement_index").entered();
        let mut pose_bytes = 0u128;
        let mut skinned_bounds = Vec::new();
        let mut subjects = Vec::with_capacity(records.len());
        let mut parts = SubjectParts::default();
        for (ordinal, p) in records.iter().enumerate() {
            let draw_parts = world.draw_parts(slots.bases[&p.base]);
            let pose = transform(p.pose);
            parts.push(ordinal, subjects.len(), draw_parts.len());
            for base in draw_parts {
                let (bounds, mesh) = match &base.geometry {
                    BaseGeometry::Primitive { primitive } => {
                        (SubjectBounds::new(pose, *primitive), None)
                    }
                    BaseGeometry::Mesh { mesh } => {
                        let slot = slots.meshes[mesh];
                        let asset = &world.meshes()[slot];
                        let bounds = if let Some(layout) = asset.skin {
                            pose_bytes += u128::from(crate::skin::pose_bytes(layout.joint_count));
                            let local = asset
                                .local_bounds_at(p.pose)
                                .map_err(|e| format!("placement {}: {e}", p.id))?;
                            skinned_bounds.push((subjects.len(), crate::skin::aabb(local)));
                            SubjectBounds::authored_mesh(
                                crate::skin::placed_transform(p.pose),
                                local,
                            )
                        } else if editor {
                            SubjectBounds::authored_mesh(pose, asset.bounds)
                        } else {
                            SubjectBounds::mesh(pose, asset.bounds)
                        };
                        (bounds, Some(slot))
                    }
                    BaseGeometry::MeshParts { .. } => {
                        unreachable!("checked drawn parts are leaves")
                    }
                };
                subjects.push(PlacementSubject {
                    bounds,
                    textures: MaterialTextures::for_base(base, slots),
                    mesh,
                })
            }
        }
        Ok(Self {
            ray: None,
            records,
            pose_bytes,
            skinned_bounds,
            index: (if editor {
                PlacementIndex::authoring(subjects)
            } else {
                PlacementIndex::new(subjects)
            })
            .with_parts(parts),
        })
    }
}

struct PreparedRoom {
    mounted_skin: Option<Arc<crate::rtgi::MountedSkinScene>>,
    static_batches: batches::BatchPlan,
    placements: PreparedPlacements,
    water: Vec<(
        Mesh,
        StandardWaterMaterial,
        Option<crate::render::water::WaterBounds>,
    )>,
    sun: Option<Sun>,
    local_lights: Option<mundus_world::LocalLights>,
    grass_patch_count: usize,
    flat_grass: Option<crate::grass::Page>,
    terrain: Option<Arc<crate::terrain::PageSource>>,
    page_source: Option<placement_pages::PreparedPageSource>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct RoomView {
    camera: Entity,
    shadows: bool,
}

pub(crate) struct LocalProbeRoom {
    pub root: Entity,
    pub placement_revision: u64,
    pub sun_revision: u64,
    pub page_revision: Option<u64>,
}

pub(crate) enum LocalProbeHold {
    Coverage,
    Budget,
}

pub(crate) enum PlacementCoverageBlocker {
    RoomRevision,
    NoDemand,
    PendingEdits,
}

#[derive(Clone, Copy, Default)]
enum Preparation {
    #[default]
    Unassigned,
    AwaitExtraction(RoomView),
    Checking(RoomView),
    Ready(RoomView),
}

impl Preparation {
    fn assign(&mut self, view: RoomView, reactivated: bool) -> bool {
        if let Self::AwaitExtraction(old) | Self::Checking(old) | Self::Ready(old) = *self
            && old == view
            && !reactivated
        {
            return false;
        }
        *self = Self::AwaitExtraction(view);
        true
    }

    fn check(&mut self) -> Option<RoomView> {
        match *self {
            // ExtractSchedule sees the pipelines queued by the previous render.
            // Wait for this assignment to run through extraction and queuing.
            Self::AwaitExtraction(view) => {
                *self = Self::Checking(view);
                None
            }
            Self::Checking(view) => Some(view),
            _ => None,
        }
    }

    fn ready(self) -> bool {
        matches!(self, Self::Ready(_))
    }

    fn view(self) -> Option<RoomView> {
        match self {
            Self::Unassigned => None,
            Self::AwaitExtraction(view) | Self::Checking(view) | Self::Ready(view) => Some(view),
        }
    }

    fn shadows(self) -> bool {
        self.view().is_some_and(|view| view.shadows)
    }
}

type DrawAsset = (Entity, Option<AssetId<Mesh>>, AssetId<StandardMaterial>);
type RenderDrawAsset = (Entity, Option<AssetId<Mesh>>, UntypedAssetId);

/// Light and placement ownership recorded by the native authoring proof.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResidentSun {
    pub root: Entity,
    pub light: Entity,
    pub placement_revision: u64,
    pub sun_revision: u64,
}

struct Resident {
    mounted_skin: Option<Arc<crate::rtgi::MountedSkinScene>>,
    ray_spot: Option<Entity>,
    terrain: Option<Arc<crate::terrain::PageSource>>,
    terrain_draws: BTreeMap<Entity, RenderDrawAsset>,
    water_draws: Vec<RenderDrawAsset>,
    coverage_ready: bool,
    terrain_display: TerrainDisplay,
    sun: Option<Entity>,
    sun_updates: sun::SunUpdates,
    sun_revision: u64,
    managed_spots: Option<Arc<[Entity]>>,
    terrain_revision: u64,
    root: Entity,
    layer: usize,
    revision: u64,
    requested_revision: u64,
    preparation: Preparation,
    placements: PlacementDraws,
    pages: Option<PageRoom>,
    direct_surface_bases: records_materials::DirectSurfaceBases,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TerrainDisplay {
    #[default]
    Waiting,
    Preview,
    Prepared,
    Visible,
}

impl TerrainDisplay {
    fn publish_preview(&mut self, coverage: bool) -> bool {
        if *self == Self::Waiting && coverage {
            *self = Self::Preview;
        }
        *self == Self::Preview
    }
}

struct PlacementDraws {
    authored_ray: Option<Arc<crate::rtgi::authored::Manifest>>,
    authoring_layout: Option<Arc<authoring::DrawLayout>>,
    packed_pick_rows: Option<packed_picking::Rows>,
    outline_parts: selection_outline::OutlineParts,
    ray_watch: placement_pages::RayDrawWatch,
    pose_bytes: u64,
    static_draws: StaticDraws,
    index: PlacementIndex,
    projection_revision: u64,
    motion_binding: Option<binding::PageBinding>,
    binding_materials: HashSet<AssetId<StandardMaterial>>,
    detail_offers: Vec<(usize, Tier, u64)>,
    texture_bindings: Vec<TextureBinding>,
    texture_slots: Vec<usize>,
    has_blended_draws: bool,
    mesh_groups: BTreeMap<usize, MeshGroup>,
    material_lod_draws: HashMap<usize, MaterialLodDraw>,
    root: Entity,
    mesh_binding_revision: u64,
    // Keep the residual identity without owning the former projection.
    forest_projection: Option<Weak<()>>,
    // Keep joint dirtiness out of the static placement and terrain tree.
    skinned_root: Option<Entity>,
    assets: Vec<DrawAsset>,
    mesh_placements: Vec<MeshPlacement>,
    packed_shadow_proofs: Option<placement_pages::PackedShadowProofs>,
}

#[derive(Default)]
struct StaticDraws {
    // The grouped entities occupy a contiguous slice of the room's physical draws.
    start: usize,
    counts: Vec<u32>,
    poses: Vec<Weak<[bevy::math::Affine3A]>>,
    mesh_slots: Vec<Option<usize>>,
    deferred: bool,
    lods: Vec<Option<SpatialDraw>>,
    planar_scales: Vec<f64>,
    reserved_bytes: u64,
    model_pages: Vec<bevy::pbr::StaticMeshPageRef>,
}

impl StaticDraws {
    fn poses(&self, draw: usize) -> Option<&Weak<[bevy::math::Affine3A]>> {
        self.poses.get(draw.checked_sub(self.start)?)
    }
    fn mesh_slot(&self, draw: usize) -> Option<usize> {
        *self.mesh_slots.get(draw.checked_sub(self.start)?)?
    }
    fn lod(&self, draw: usize) -> Option<&SpatialDraw> {
        self.lods.get(draw.checked_sub(self.start)?)?.as_ref()
    }
    fn lod_mut(&mut self, draw: usize) -> Option<&mut SpatialDraw> {
        self.lods.get_mut(draw.checked_sub(self.start)?)?.as_mut()
    }
    fn lod_and_poses_mut(
        &mut self,
        draw: usize,
    ) -> Option<(&mut SpatialDraw, &Weak<[bevy::math::Affine3A]>)> {
        let index = draw.checked_sub(self.start)?;
        Some((self.lods.get_mut(index)?.as_mut()?, self.poses.get(index)?))
    }
}

impl PlacementDraws {
    fn forward_primitives(&self) -> bool {
        !self.has_blended_draws
            && self.mesh_groups.is_empty()
            && self.texture_slots.is_empty()
            && self.skinned_root.is_none()
    }

    fn independent_rigid_draws(&self) -> bool {
        self.static_draws.counts.is_empty()
            && self.skinned_root.is_none()
            && !self.index.has_multiple_parts()
            && self.mesh_placements.len() == self.assets.len()
    }

    fn lod_pixels(&self, draw: usize) -> Option<u32> {
        let lod = self.static_draws.lod(draw)?;
        self.motion_binding
            .as_ref()
            .zip(self.static_draws.mesh_slot(draw))
            .and_then(|(sample, slot)| sample.retained_footprint(slot, lod))
            .or(Some(lod.pixels))
    }

    fn empty(root: Entity) -> Self {
        Self {
            authored_ray: None,
            authoring_layout: None,
            packed_pick_rows: None,
            outline_parts: default(),
            ray_watch: default(),
            pose_bytes: 0,
            static_draws: default(),
            index: PlacementIndex::new(Vec::new()),
            projection_revision: 0,
            motion_binding: None,
            binding_materials: HashSet::new(),
            detail_offers: Vec::new(),
            texture_bindings: Vec::new(),
            texture_slots: Vec::new(),
            has_blended_draws: false,
            mesh_groups: BTreeMap::new(),
            material_lod_draws: HashMap::new(),
            root,
            mesh_binding_revision: 0,
            forest_projection: None,
            skinned_root: None,
            assets: Vec::new(),
            mesh_placements: Vec::new(),
            packed_shadow_proofs: None,
        }
    }

    fn log_batches(&self, event: &str, space: &str) {
        info!(
            "static_mesh_batches event={event} space={space} batches={} instances={} mesh_draws={} mesh_placements={} reserved_bytes={}",
            self.static_draws.counts.len(),
            self.static_draws
                .counts
                .iter()
                .copied()
                .map(u64::from)
                .sum::<u64>(),
            self.mesh_groups
                .values()
                .map(|g| g.draws.len())
                .sum::<usize>(),
            self.mesh_placements.len(),
            self.static_draws.reserved_bytes,
        );
    }
    fn draws(&self) -> impl Iterator<Item = RenderDrawAsset> + '_ {
        self.assets
            .iter()
            .map(|&(entity, mesh, material)| (entity, mesh, material.untyped()))
    }
}

impl Resident {
    fn draw_sets(&self) -> impl Iterator<Item = &PlacementDraws> + '_ {
        std::iter::once(&self.placements).chain(self.pages.iter().flat_map(PageRoom::draws))
    }

    fn pose_bytes(&self) -> u64 {
        self.draw_sets().map(|draws| draws.pose_bytes).sum()
    }

    fn covered(&self) -> bool {
        self.terrain.is_none() || self.coverage_ready
    }
    fn prepared_view(&self) -> Option<RoomView> {
        match self.preparation {
            Preparation::Ready(view)
                if self.covered() && self.revision == self.requested_revision =>
            {
                Some(view)
            }
            _ => None,
        }
    }

    fn ready_view(&self) -> Option<RoomView> {
        self.prepared_view()
            .filter(|_| self.pages.as_ref().is_none_or(PageRoom::ready))
    }

    fn motion_view(&self) -> Option<RoomView> {
        if self.pages.as_ref().and_then(PageRoom::motion_sun).is_some() {
            self.prepared_view()
        } else {
            self.ready_view()
        }
    }

    fn draws(&self) -> impl Iterator<Item = RenderDrawAsset> + '_ {
        self.placements
            .draws()
            .chain(self.terrain_draws.values().copied())
            .chain(self.water_draws.iter().copied())
    }
}

struct TextureBinding {
    role: TextureFormat,
    slot: usize,
    material: AssetId<StandardMaterial>,
    ordinal: usize,
}

#[derive(Default)]
struct MeshGroup {
    draws: Vec<usize>,
    // Spatial rigid batches occupy the prefix. Remaining draws share the active handle.
    spatial_count: usize,
    material_draws: Vec<usize>,
    spatial_material_draws: usize,
    deferred_material_batches: bool,
    material_dependencies: Box<[AssetId<StandardMaterial>]>,
    material_draw_revision: Option<(u64, u64, bool, bool)>,
    material_draw_tiers: Vec<AssetId<Mesh>>,
    material_draw_priority: u64,
    separate_main_color: bool,
    view_revision: Option<(u64, bool)>,
    available_meshes: [Option<AssetId<Mesh>>; 3],
    retained_mesh: Option<AssetId<Mesh>>,
    main_detail: Option<MainDetailLod>,
    main_detail_savings: u64,
    main_visual: Option<MainVisualLods>,
    main_view_revision: Option<u64>,
    radial_binding: Option<binding::RadialBinding>,
    forest_residual_only: bool,
    forest_singletons: Option<Box<ForestSingletonLods>>,
    // Placements using the shared handle. Each spatial batch owns its member list.
    members: Vec<usize>,
    bound: Option<AssetId<Mesh>>,
    /// Only skinned direct groups have a cursor. Joints are installed once.
    installed_skins: Option<usize>,
}

#[derive(Default)]
struct BindingTimings {
    candidate_eligibility: Duration,
    selection: Duration,
}

#[derive(Default)]
struct BindingWork {
    timings: Option<BindingTimings>,
    #[cfg(feature = "tracy")]
    trace_spatial_groups: bool,
    groups: usize,
    heading_groups: usize,
    hidden_color_groups: usize,
    radial_color_groups: usize,
    radial_threshold_groups: usize,
    radial_threshold_forest_groups: usize,
    radial_threshold_material_groups: usize,
    radial_threshold_singleton_groups: usize,
    radial_threshold_early_groups: usize,
    radial_threshold_reused_groups: usize,
    radial_threshold_reused_draws: usize,
    radial_threshold_scanned_draws: usize,
    color_selections: usize,
    material_draws: usize,
    spatial_lod_groups: usize,
    spatial_candidates: usize,
    spatial_material_checks: usize,
    spatial_draws: usize,
    shared_draws: usize,
    component_commands: usize,
    detail_offers: usize,
}

impl BindingWork {
    fn new(report_work: bool) -> Self {
        Self {
            timings: report_work.then(BindingTimings::default),
            #[cfg(feature = "tracy")]
            trace_spatial_groups: binding::trace_spatial_groups(),
            ..Default::default()
        }
    }

    fn begin_selection(&mut self, candidate_started: Option<Instant>) -> Option<Instant> {
        let (timings, started) = self.timings.as_mut().zip(candidate_started)?;
        let now = Instant::now();
        timings.candidate_eligibility += now.duration_since(started);
        Some(now)
    }

    fn finish_selection(&mut self, started: Option<Instant>, detail_offers: usize) {
        if let Some((timings, started)) = self.timings.as_mut().zip(started) {
            self.detail_offers += detail_offers;
            timings.selection += started.elapsed();
        }
    }
}

struct RetiringSkins {
    bytes: u64,
    draws: Vec<Entity>,
}

struct HeldSkins {
    bytes: u128,
    revision: u64,
    author_revision: u64,
}

pub(crate) struct BoundPlacement<'a> {
    pub record: &'a Placement,
    pub ordinal: usize,
    pub entity: Entity,
    pub mesh: AssetId<Mesh>,
    pub material: AssetId<StandardMaterial>,
    pub member: Option<usize>,
    pub lod_pixels: Option<u32>,
}

struct MeshPlacement {
    record: Arc<Placement>,
    ordinal: usize,
    subject: usize,
    draw: usize,
}

/// Authored identity survives visual handle swaps and is recovered from
/// the same records after a room unload, edit, or process restart.
#[derive(Component)]
pub struct PlacementIdentity {
    pub space: Arc<str>,
    pub record: Arc<Placement>,
}

struct Load {
    id: u64,
    space: String,
    revision: u64,
    author_revision: u64,
    source: &'static str,
    cancelled: bool,
    changed_surface_bases: BTreeSet<usize>,
    task: Task<LoadResult>,
}

struct LoadResult {
    raw_bytes: usize,
    result: Result<LoadedRoom, String>,
    direct_surface_bases: records_materials::DirectSurfaceBases,
}

#[expect(
    clippy::large_enum_variant,
    reason = "At most one room load is in flight; carry its prepared data directly into publication"
)]
enum LoadedRoom {
    Admission(PreparedRoom, Option<Box<LoadedAuthoringScene>>),
    Refresh(authoring::PoseRefresh),
}

#[derive(Resource)]
pub struct Stream {
    package_terrain: BTreeMap<String, crate::terrain::PackageTerrainBinding>,
    packed_editor_picking: bool,
    editor_terrain_picking: bool,
    editing_draw: Option<placement_edit::PreviewDraw>,
    editing_exclusion: Option<PlacementExclusion>,
    pub(crate) ray_draw_allowance: Duration,
    pub(crate) ray_spot_id: Option<String>,
    pub(crate) ray_environment: Option<crate::rtgi::environment::EnvironmentBudget>,
    author_trace: Option<authoring::Trace>,
    vfs: Arc<Vfs>,
    delay: Duration,
    /// Installed once before streaming when startup opts particular rooms into resolved placements.
    effective_placements: Option<BTreeMap<String, EffectivePlacementSource>>,
    keyed_placements: Option<KeyedPlacementSource>,
    placement_lookup_session: Arc<placement_lookup::Session>,
    editor_forest_source: Option<forest_source::EditorForestSource>,
    inflight: Option<Load>,
    page_work: PageWork,
    pub(crate) placement_page_apply_budget: Duration,
    pub(crate) placement_page_jobs: usize,
    pub(crate) placement_page_read_bytes: u64,
    page_apply_debt: Duration,
    pub(crate) require_all_placement_pages: bool,
    placement_step: Option<PlacementEyes>,
    pub(crate) crossing_portal: Option<String>,
    packed_page_admission: Option<String>,
    placement_assets: PlacementAssets,
    resident: BTreeMap<String, Resident>,
    pub(crate) model_page_budget: Option<Arc<bevy::render::dedicated_memory::DedicatedGpuBudget>>,
    pub(crate) model_page_pool: Option<Arc<bevy::pbr::StaticMeshPagePool>>,
    pub(crate) model_host_account: Option<crate::memory::Account>,
    pub(crate) static_mesh_batch: bool,
    pub(crate) static_mesh_batch_cell_meters: NonZeroU32,
    pub(crate) static_mesh_batch_spatial_lod: bool,
    pub(crate) planar_lods: bool,
    pub(crate) static_mesh_batch_deferred: bool,
    forest_leaf_batches: Option<ForestLeafBatches>,
    editor_forest_leaf_batches: Option<(String, Arc<GroupPlacementBases>)>,
    forest_deferred_singletons: Option<ForestDeferredSingletons>,
    draw_lod_trace: Option<DrawLodTrace>,
    slot_bindings: HashMap<usize, Option<MeshSlotBinding>>,
    binding_wakeups: binding::BindingWakeups,
    binding_pages: binding::BindingPages,
    retired_detail_offers: Vec<(usize, Tier, u64)>,
    pub(crate) skin_settings: crate::config::SkinSettings,
    pub(crate) skin_seconds: f64,
    skin_installs: crate::skin::InstallQueue,
    held_skins: HashMap<String, HeldSkins>,
    retiring_skins: Vec<RetiringSkins>,
    /// Changes when the placement inputs visible to demand are published or removed.
    placement_revision: u64,
    placement_demand_additions: Vec<(String, mundus_world::PlacementPageId)>,
    placement_demand_changes: demand::PageChanges,
    failed: HashMap<String, u64>,
    rebuild_record_rooms: BTreeSet<String>,
    edit_epoch: u64,
    pub(crate) terrain_changes: BTreeMap<String, TerrainChanges>,
    pub revision: u64,
    pub aperture_ready: bool,
    pub discarded: u32,
    pub requested: u32,
}

/// One immutable prelaunch cut; unselected spaces retain their ordinary catalog path.
pub(crate) struct StartupPlacementCut {
    vfs: Arc<Vfs>,
    world: Arc<mundus_world::NativeWorld>,
    rooms: BTreeMap<String, EffectivePlacementSource>,
    keyed: Option<KeyedPlacementSource>,
    pub(crate) receipts: BTreeMap<String, StartupPlacementReceipt>,
}

type PlacementIdentities =
    BTreeMap<String, BTreeMap<String, (mundus_records::PlacementKey, mundus_records::PackageId)>>;

struct KeyedPlacementSource {
    locator: Arc<mundus_world::KeyedPlacementLocator>,
    identities_by_id: PlacementIdentities,
    receipts: serde_json::Value,
}

pub(crate) type StartupPlacementRooms = BTreeMap<String, BTreeSet<String>>;

struct EffectivePlacementSource {
    pages: Arc<PlacementPages>,
    authority: [u8; 32],
    lookup: Result<Option<Arc<mundus_world::PlacementLookup>>, Arc<mundus_world::WorldError>>,
    legacy_index_matches: bool,
}

struct ForestDeferredSingletons {
    space: String,
    parent: HlodNode,
    source: Weak<PlacementPages>,
    bases: Arc<GroupPlacementBases>,
}

struct ForestLeafBatches {
    source: Weak<PlacementPages>,
    bases: Arc<GroupPlacementBases>,
}

impl EffectivePlacementSource {
    fn source(&self) -> (&Arc<PlacementPages>, [u8; 32]) {
        (&self.pages, self.authority)
    }
}

pub(crate) struct StartupPlacementReceipt {
    pub(crate) placements: u64,
    pub(crate) reads: mundus_world::PlacementResolveReads,
    pub(crate) publication: Option<mundus_vfs::DeltaPublishStats>,
    pub(crate) legacy_index_matches: bool,
    pub(crate) geometry_key: [u8; 32],
    pub(crate) page_backing: [u8; 32],
    pub(crate) locator_backing: [u8; 32],
    pub(crate) effective_pack: std::path::PathBuf,
    pub(crate) effective_index: String,
    pub(crate) page_changes: Vec<mundus_world::PlacementPageChange>,
}

impl std::fmt::Debug for StartupPlacementReceipt {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("StartupPlacementReceipt")
            .field("placements", &self.placements)
            .field("reads", &self.reads)
            .field("publication", &self.publication)
            .field("legacy_index_matches", &self.legacy_index_matches)
            .field("geometry_key", &self.geometry_key)
            .field("page_backing", &self.page_backing)
            .field("locator_backing", &self.locator_backing)
            .field("changed_pages", &self.page_changes.len())
            .finish()
    }
}

impl StartupPlacementCut {
    /// Select affected rooms using the exact authenticated world before resolving them.
    #[cfg(test)]
    pub(crate) fn resolve_scoped(
        vfs: Arc<Vfs>,
        world: Arc<mundus_world::NativeWorld>,
        cache_root: &std::path::Path,
        max_world_bytes: u64,
        budget: mundus_world::PlacementResolveBudget,
        select_rooms: impl FnOnce(
            &mundus_world::NativeWorld,
            &Vfs,
            BTreeSet<String>,
        ) -> Result<StartupPlacementRooms, String>,
        current: impl Fn() -> bool,
    ) -> Result<Self, String> {
        Self::resolve_with_keys(
            vfs,
            world,
            cache_root,
            max_world_bytes,
            budget,
            None,
            None,
            select_rooms,
            current,
        )
    }

    pub(crate) fn resolve_with_keys(
        vfs: Arc<Vfs>,
        world: Arc<mundus_world::NativeWorld>,
        cache_root: &std::path::Path,
        max_world_bytes: u64,
        budget: mundus_world::PlacementResolveBudget,
        keyed: Option<crate::placement_startup::KeyedStartupInputs<'_>>,
        keyed_read_per_room: Option<u64>,
        select_rooms: impl FnOnce(
            &mundus_world::NativeWorld,
            &Vfs,
            BTreeSet<String>,
        ) -> Result<StartupPlacementRooms, String>,
        current: impl Fn() -> bool,
    ) -> Result<Self, String> {
        let mut source =
            mundus_world::PackedPlacementSource::load_prepared(&vfs, max_world_bytes, world)
                .map_err(|e| e.to_string())?
                .with_lookup();
        if let Some(keyed) = &keyed {
            source = source.with_projection(Arc::clone(&keyed.projection.pages));
        }
        let discovery = source
            .discover_geometry_changes(budget.metadata_bytes, &current)
            .map_err(|error| error.to_string())?;
        let scope = select_rooms(source.world(), &vfs, discovery.changed_rooms)?;
        let mut rooms = BTreeMap::new();
        let mut receipts = BTreeMap::new();
        for (id, cooked) in scope {
            let resolved = crate::startup::retry_cache_publication(|| {
                source.resolve_with_cooked_candidates_if_current(
                    &id, &vfs, cache_root, budget, &cooked, &current,
                )
            })
            .map_err(|e| e.to_string())?;
            let key = PlacementPages::index_key(&source.world().id, &id);
            let legacy_index_matches = match vfs.resource_fingerprint(&key, 0) {
                Ok(original) => original.fingerprint == resolved.pages.index_fingerprint(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.to_string()),
            };
            let lookup = resolved
                .open_lookup(
                    budget
                        .metadata_bytes
                        .saturating_sub(resolved.reads.metadata_bytes),
                )
                .map_err(Arc::new);
            receipts.insert(
                id.clone(),
                StartupPlacementReceipt {
                    placements: resolved.pages.placement_count(),
                    reads: resolved.reads,
                    publication: resolved.publication,
                    legacy_index_matches,
                    geometry_key: resolved.geometry_key,
                    page_backing: resolved.pages.index_fingerprint().digest,
                    locator_backing: resolved.locator_backing,
                    effective_pack: resolved.directory,
                    effective_index: key,
                    page_changes: resolved.page_changes,
                },
            );
            rooms.insert(
                id,
                EffectivePlacementSource {
                    pages: resolved.pages,
                    authority: resolved.authority,
                    lookup,
                    legacy_index_matches,
                },
            );
        }
        let keyed = keyed
            .map(|keyed| {
                use mundus_world::{
                    KeyedPlacementBinding, KeyedPlacementLocator, KeyedPlacementLocatorBudget,
                };
                crate::startup::require_current(&current).map_err(|error| error.to_string())?;
                let pages = keyed
                    .projection
                    .pages
                    .spaces()
                    .map(|room| {
                        let effective = rooms.get(room).ok_or_else(|| {
                            format!("projected placement space {room} has no sealed pages")
                        })?;
                        Ok((room.to_owned(), Arc::clone(&effective.pages)))
                    })
                    .collect::<Result<BTreeMap<_, _>, String>>()?;
                let directory = cache_root.join("keyed-locator");
                let host_bytes = crate::startup::host_budget(keyed.memory);
                // An authored policy gives read allowances per selected room.
                // Automatic preparation bounds hot allocations independently
                // of the bytes streamed cumulatively across many pages.
                let read_bytes = keyed_read_per_room.map_or(u64::MAX, |per_room| {
                    per_room.saturating_mul(pages.len().max(1) as u64)
                });
                let (locator, stats) = crate::startup::retry_cache_publication(|| {
                    KeyedPlacementLocator::prepare(
                        &directory,
                        &source.world().id,
                        &pages,
                        &keyed.projection.bindings,
                        KeyedPlacementLocatorBudget {
                            host_bytes,
                            read_bytes,
                            published_bytes: budget.published_bytes,
                        },
                    )
                })
                .map_err(|error| error.to_string())?;
                let mut identities_by_id = PlacementIdentities::new();
                if keyed.retain_identities_by_id {
                    for (key, binding) in &keyed.projection.bindings {
                        if let KeyedPlacementBinding::Found {
                            room, id, provider, ..
                        } = binding
                        {
                            identities_by_id
                                .entry(room.clone())
                                .or_default()
                                .insert(id.clone(), (key.clone(), provider.clone()));
                        }
                    }
                }
                let receipts = serde_json::json!({
                    "authority": blake3::Hash::from_bytes(locator.authority()).to_hex().to_string(),
                    "pack_path": directory,
                    "index_key": KeyedPlacementLocator::INDEX_KEY,
                    "reused": stats.reused,
                    "index_read_bytes": stats.index_read_bytes,
                    "buckets_read": stats.buckets_read,
                    "bucket_read_bytes": stats.bucket_read_bytes,
                    "pages_read": stats.pages_read,
                    "page_read_bytes": stats.page_read_bytes,
                    "changed_buckets": stats.changed_buckets,
                    "changed_entries": stats.changed_entries,
                    "added_entries": stats.added_entries,
                    "removed_entries": stats.removed_entries,
                    "shifted_rows": stats.shifted_rows,
                    "published_bytes": stats.published_bytes,
                });
                Ok::<_, String>(KeyedPlacementSource {
                    locator: Arc::new(locator),
                    identities_by_id,
                    receipts,
                })
            })
            .transpose()?;
        Ok(Self {
            vfs,
            world: source.world().clone(),
            rooms,
            keyed,
            receipts,
        })
    }

    pub(crate) fn world(&self) -> &Arc<mundus_world::NativeWorld> {
        &self.world
    }

    pub(crate) fn room(&self, space: &str) -> Option<(&Arc<PlacementPages>, [u8; 32])> {
        self.rooms.get(space).map(EffectivePlacementSource::source)
    }

    pub(crate) fn keyed_receipts(&self) -> Option<&serde_json::Value> {
        self.keyed.as_ref().map(|keyed| &keyed.receipts)
    }
}

/// Authoring and camera ownership for a pixel sampled by the renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlacementPickContext {
    pub(crate) root: Entity,
    revision: u64,
    camera: Entity,
    pages: u64,
    preview: Option<(Entity, u64)>,
}

pub(crate) struct PlacementPick<'a> {
    pub(crate) id: &'a str,
    pub(crate) identity: Option<(&'a PlacementKey, &'a PackageId)>,
    pub(crate) page: Option<PlacementPageId>,
}

fn editor_pick_tag(ordinal: usize) -> Option<u32> {
    u32::try_from(ordinal).ok()?.checked_add(1)
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct StartupMeshCoverage {
    pub ready: bool,
    pub room_ready: bool,
    pub required: usize,
    pub confirmed: usize,
    pub slots: Vec<crate::geometry::StartupMeshSlot>,
}

impl Stream {
    pub(crate) fn has_static_mesh_draw(&self, space: &str, slot: usize) -> bool {
        self.resident.get(space).is_some_and(|room| {
            room.draw_sets().any(|draws| {
                let start = draws.static_draws.start;
                let batch = start..start + draws.static_draws.counts.len();
                draws
                    .mesh_groups
                    .get(&slot)
                    .and_then(|g| g.draws.first())
                    .is_some_and(|draw| batch.contains(draw))
            })
        })
    }

    pub(crate) fn mounted_has_skin(&self, space: &str) -> bool {
        self.resident
            .get(space)
            .is_some_and(|r| r.pages.is_none() && r.placements.pose_bytes != 0)
    }

    pub(crate) fn mounted_skin_scene(
        &self,
        space: &str,
        eye: Entity,
    ) -> Option<(Entity, &Arc<crate::rtgi::MountedSkinScene>)> {
        let room = self.resident.get(space)?;
        (self.aperture_ready
            && room.ready_view()?.camera == eye
            && !room.sun_updates.pending_authored()
            && !self.terrain_changes.contains_key(space))
        .then_some((room.root, room.mounted_skin.as_ref()?))
    }

    pub(crate) fn room_ray_spot(&self, space: &str) -> Option<(Entity, Entity)> {
        let room = self.resident.get(space)?;
        Some((room.root, room.ray_spot?))
    }

    pub(crate) fn managed_spot_rooms(
        &self,
    ) -> impl Iterator<Item = (&str, Entity, &Arc<[Entity]>)> {
        self.resident.iter().filter_map(|(space, room)| {
            room.managed_spots
                .as_ref()
                .map(|spots| (space.as_str(), room.root, spots))
        })
    }

    pub(crate) fn room_sun(&self, space: &str) -> Option<Entity> {
        self.resident.get(space)?.sun
    }

    pub(crate) fn resident_sun(&self, space: &str) -> Option<ResidentSun> {
        let room = self.resident.get(space)?;
        let light = room.sun?;
        (!room.sun_updates.pending_authored() && room.revision == room.requested_revision)
            .then_some(ResidentSun {
                root: room.root,
                light,
                placement_revision: room.revision,
                sun_revision: room.sun_revision,
            })
    }

    pub(crate) fn exterior_sun(&self, space: &str) -> Option<Entity> {
        let resident = self.resident.get(space)?;
        resident.terrain.as_ref()?;
        resident.sun
    }

    pub(crate) fn ready_shadow_room(&self, space: &str, camera: Entity) -> Option<Entity> {
        let room = self.resident.get(space)?;
        let view = room.motion_view()?;
        (self.aperture_ready && view.camera == camera && view.shadows).then_some(room.root)
    }

    /// The base room and the eye must agree. Each covered placement page
    /// proves its own preparation independently of neighboring pages.
    pub(crate) fn ready_forest_room(&self, space: &str, camera: Entity) -> Option<Entity> {
        let room = self.resident.get(space)?;
        (self.aperture_ready
            && room.covered()
            && room.revision == room.requested_revision
            && matches!(room.preparation, Preparation::Ready(view) if view.camera == camera))
        .then_some(room.root)
    }

    pub fn new(vfs: Arc<Vfs>, delay: Duration) -> Self {
        Self {
            package_terrain: BTreeMap::new(),
            packed_editor_picking: false,
            editor_terrain_picking: false,
            ray_environment: None,
            ray_spot_id: None,
            ray_draw_allowance: Duration::ZERO,
            author_trace: None,
            vfs,
            delay,
            effective_placements: None,
            keyed_placements: None,
            placement_lookup_session: Arc::default(),
            editor_forest_source: None,
            inflight: None,
            page_work: default(),
            placement_page_apply_budget: Duration::from_micros(
                DEFAULT_PLACEMENT_PAGE_APPLY_BUDGET_US.get(),
            ),
            page_apply_debt: Duration::ZERO,
            placement_page_jobs: crate::config::DEFAULT_PLACEMENT_PAGE_JOBS,
            placement_page_read_bytes: crate::config::DEFAULT_PLACEMENT_PAGE_READ_BYTES.get(),
            require_all_placement_pages: false,
            placement_step: None,
            crossing_portal: None,
            packed_page_admission: None,
            placement_assets: default(),
            resident: BTreeMap::new(),
            model_page_budget: None,
            model_page_pool: None,
            model_host_account: None,
            static_mesh_batch: false,
            static_mesh_batch_cell_meters: DEFAULT_STATIC_MESH_BATCH_CELL_METERS,
            static_mesh_batch_spatial_lod: false,
            planar_lods: false,
            static_mesh_batch_deferred: false,
            forest_leaf_batches: None,
            editor_forest_leaf_batches: None,
            forest_deferred_singletons: None,
            draw_lod_trace: None,
            slot_bindings: default(),
            binding_wakeups: default(),
            binding_pages: default(),
            retired_detail_offers: Vec::new(),
            skin_settings: default(),
            skin_seconds: 0.0,
            skin_installs: default(),
            held_skins: default(),
            retiring_skins: default(),
            placement_revision: 0,
            placement_demand_additions: Vec::new(),
            placement_demand_changes: default(),
            failed: HashMap::new(),
            rebuild_record_rooms: BTreeSet::new(),
            editing_draw: None,
            editing_exclusion: None,
            edit_epoch: 0,
            terrain_changes: BTreeMap::new(),
            revision: 0,
            aperture_ready: false,
            discarded: 0,
            requested: 0,
        }
    }

    pub(crate) fn enable_editor_terrain_picking(&mut self) {
        self.editor_terrain_picking = true;
    }

    pub(crate) fn tag_editor_terrain(&self, commands: &mut Commands, entity: Entity) {
        if self.editor_terrain_picking {
            commands.entity(entity).insert(MeshTag::new(TERRAIN_PICK_TAG));
        }
    }

    pub(crate) fn enable_packed_editor_picking(&mut self) {
        self.packed_editor_picking = true;
    }

    pub fn trace_authoring(&mut self, dir: &std::path::Path, editor: &Editor) -> io::Result<()> {
        let mut trace = authoring::Trace::open(dir)?;
        trace.event("open", None, "", (0, 0), editor)?;
        self.author_trace = Some(trace);
        Ok(())
    }

    pub(crate) fn trace_draw_lods(&mut self, dir: &std::path::Path) -> io::Result<()> {
        self.draw_lod_trace = Some(DrawLodTrace::new(dir)?);
        Ok(())
    }

    pub(crate) fn authored_ray_scene(
        &self,
        space: &str,
    ) -> Option<(Entity, &Arc<crate::rtgi::authored::Manifest>)> {
        self.ready(space)
            .then(|| self.prepared_authored_ray_scene(space))
            .flatten()
    }

    /// The canonical streamed manifest can prepare a private job while independent
    /// view pipelines and terrain draws finish admission. This does not admit a draw.
    pub(crate) fn prepared_authored_ray_scene(
        &self,
        space: &str,
    ) -> Option<(Entity, &Arc<crate::rtgi::authored::Manifest>)> {
        let room = self.resident.get(space)?;
        if room.revision != room.requested_revision
            || self.terrain_changes.contains_key(space)
            || room.pages.is_some()
        {
            return None;
        }
        Some((room.root, room.placements.authored_ray.as_ref()?))
    }

    pub fn placement_changed(&mut self, space: &str) {
        if let Some(room) = self.resident.get_mut(space) {
            self.revision += 1;
            room.requested_revision = self.revision;
        }
    }

    pub(crate) fn placement_changed_at(&mut self, space: &str, ordinal: usize) {
        self.placement_changed(space);
        if let Some(pages) = self
            .resident
            .get_mut(space)
            .and_then(|room| room.pages.as_mut())
        {
            pages.mark_editor_change(ordinal);
        }
    }

    pub(crate) fn sun_changed(&mut self, space: &str, sun: Sun) {
        if let Some(room) = self.resident.get_mut(space) {
            room.sun_updates.request_authored(sun);
        }
    }

    /// Capture can reuse the ordinary stream only when the complete forward
    /// primitive room is ready for the current eye, including off-screen pages.
    pub(crate) fn local_probe_room(
        &self,
        space: &str,
        eye: Entity,
        admits: impl FnOnce(usize) -> bool,
    ) -> Result<LocalProbeRoom, LocalProbeHold> {
        let room = self.resident.get(space).ok_or(LocalProbeHold::Coverage)?;
        let view = room.prepared_view().ok_or(LocalProbeHold::Coverage)?;
        if view.camera != eye || room.terrain.is_some() || !room.placements.forward_primitives() {
            return Err(LocalProbeHold::Coverage);
        }
        let page_draws = room
            .pages
            .as_ref()
            .map_or(Some(0), PageRoom::local_probe_placement_count)
            .ok_or(LocalProbeHold::Coverage)?;
        let draws = room
            .placements
            .assets
            .len()
            .checked_add(page_draws)
            .ok_or(LocalProbeHold::Budget)?;
        if !admits(draws) {
            return Err(LocalProbeHold::Budget);
        }
        let page_revision = room
            .pages
            .as_ref()
            .map(|pages| {
                pages
                    .local_probe_coverage(view)
                    .ok_or(LocalProbeHold::Coverage)
            })
            .transpose()?;
        Ok(LocalProbeRoom {
            root: room.root,
            placement_revision: room.revision,
            sun_revision: room.sun_revision,
            page_revision,
        })
    }

    pub(crate) fn room_revision(&self, space: &str) -> u64 {
        self.resident
            .get(space)
            .map_or(0, |r| r.requested_revision.max(r.sun_revision))
    }

    fn requested_placement_revision(&self, space: &str) -> u64 {
        self.resident.get(space).map_or(0, |r| r.requested_revision)
    }

    pub(crate) fn planar_draw_lods(
        &self,
        space: &str,
        geometry: &MeshStream,
        view: &crate::texture::CullingVolume,
        choices: &mut bevy::pbr::PlanarMeshLods,
    ) {
        let Some(room) = self.resident.get(space) else {
            return;
        };
        for draws in room.draw_sets() {
            for (&slot, group) in &draws.mesh_groups {
                let leases = geometry.planar_lod_leases(slot);
                if leases.iter().filter(|lease| lease.is_some()).count() < 2 {
                    continue;
                }
                for &draw in &group.draws[..group.spatial_count] {
                    if draws.material_lod_draws.contains_key(&draw) {
                        continue;
                    }
                    let (entity, Some(source), material) = draws.assets[draw] else {
                        continue;
                    };
                    let Some(spatial) = draws.static_draws.lod(draw) else {
                        continue;
                    };
                    let Some(&max_scale) = draws
                        .static_draws
                        .planar_scales
                        .get(draw - draws.static_draws.start)
                    else {
                        continue;
                    };
                    let Some(poses) = draws.static_draws.poses(draw) else {
                        continue;
                    };
                    let Some(scale) = view.planar_pixels_per_meter(spatial.bounds) else {
                        continue;
                    };
                    if let Some((from, to, target)) =
                        geometry.planar_lod_choice(slot, leases, source, scale * max_scale)
                    {
                        choices.insert(entity, source, material, target, from, to, poses.clone());
                    }
                }
            }
        }
    }

    pub(crate) fn reflection_room(&self, space: &str) -> Option<(Entity, u64, u64)> {
        let room = self.resident.get(space)?;
        Some((
            room.root,
            room.requested_revision.max(room.sun_revision),
            room.terrain_revision,
        ))
    }

    /// The streamed raster, authored light and terrain must belong to the
    /// current main eye before publishing a reflected image.
    pub(crate) fn planar_source_room(
        &self,
        space: &str,
        eye: Entity,
        terrain: &crate::terrain::TerrainStream,
        position: Vec3,
    ) -> Option<(Entity, u64, u64)> {
        let room = self.resident.get(space)?;
        if !self.aperture_ready
            || self.terrain_changes.contains_key(space)
            || room.sun_updates.pending_authored()
            || room.ready_view()?.camera != eye
            || (room.terrain.is_some() && !terrain.reflection_ready(space, room.root, position))
        {
            return None;
        }
        self.reflection_room(space)
    }

    pub fn terrain_changed(
        &mut self,
        space: String,
        pages: BTreeSet<[u32; 2]>,
        samples: Vec<mundus_world::TerrainSampleChange>,
    ) {
        self.edit_epoch += 1;
        if let Some(room) = self.resident.get_mut(&space) {
            // The work queue is drained by the terrain system. Keep this
            // resident's source epoch after the handoff.
            room.terrain_revision = self.edit_epoch;
        }
        let (epoch, dirty, changes) = self.terrain_changes.entry(space).or_default();
        *epoch = self.edit_epoch;
        dirty.extend(pages);
        changes.extend(samples);
    }

    pub fn ready(&self, space: &str) -> bool {
        self.aperture_ready
            && self
                .resident
                .get(space)
                .and_then(Resident::ready_view)
                .is_some()
    }

    pub(crate) fn initial_terrain_coverage(
        &self,
        space: &str,
        eye: Vec3,
        terrain: &crate::terrain::TerrainStream,
    ) -> crate::terrain::StartupTerrainCoverage {
        let Some(room) = self.resident.get(space) else {
            return default();
        };
        if room.terrain.is_none() {
            return crate::terrain::StartupTerrainCoverage {
                ready: true,
                ..default()
            };
        }
        terrain.revealed_coverage(space, eye)
    }

    pub(crate) fn motion_ready(&self, space: &str) -> bool {
        self.aperture_ready
            && self
                .resident
                .get(space)
                .and_then(Resident::motion_view)
                .is_some()
    }

    pub(crate) fn placement_inspection_counters(&self) -> serde_json::Value {
        let pages: std::collections::BTreeMap<_, _> = self
            .resident
            .iter()
            .map(|(name, room)| {
                (
                    name,
                    room.pages
                        .as_ref()
                        .map_or(0, PageRoom::publication_revision),
                )
            })
            .collect();
        serde_json::json!({
            "room_requests": self.requested,
            "page_revisions": pages,
            "locator_authority": self.keyed_placements.as_ref()
                .map(|source| blake3::Hash::from_bytes(source.locator.authority()).to_hex().to_string()),
        })
    }

    pub(crate) fn placement_pick_context(
        &self,
        space: &str,
        main_camera: Entity,
    ) -> Option<PlacementPickContext> {
        let room = self.resident.get(space)?;
        let pickable = room.placements.index.is_authoring()
            || room.placements.packed_pick_rows.is_some()
            || room
                .pages
                .as_ref()
                .is_some_and(|pages| pages.is_authoring() || pages.has_packed_picking());
        if !self.aperture_ready
            || !pickable
            || room.pages.as_ref().is_some_and(PageRoom::has_pending_edits)
        {
            return None;
        }
        // The sampled fragment certifies its own page's render readiness. A
        // neighboring page can be pending without invalidating the entire eye.
        (room.prepared_view()?.camera == main_camera).then_some(PlacementPickContext {
            root: room.root,
            revision: room.revision,
            camera: main_camera,
            pages: room
                .pages
                .as_ref()
                .map_or(0, PageRoom::publication_revision),
            preview: self
                .placement_preview_draw(space)
                .map(|draw| (draw.root, draw.source_revision)),
        })
    }

    pub(crate) fn editor_pick_ordinal(
        &self,
        space: &str,
        context: PlacementPickContext,
        tag: u32,
    ) -> Option<usize> {
        if tag == TERRAIN_PICK_TAG || self.placement_pick_context(space, context.camera)? != context {
            return None;
        }
        let ordinal = usize::try_from(tag.checked_sub(1)?).ok()?;
        let room = self.resident.get(space)?;
        let contains = room.pages.as_ref().map_or_else(
            || {
                room.placements.index.is_authoring()
                    && ordinal < room.placements.index.placement_count()
            },
            |pages| pages.contains_authored_ordinal(ordinal),
        );
        contains.then_some(ordinal)
    }

    pub(crate) fn editor_pick_placement(
        &self,
        space: &str,
        context: PlacementPickContext,
        tag: u32,
    ) -> Option<PlacementPick<'_>> {
        if self.placement_pick_context(space, context.camera)? != context {
            return None;
        }
        let ordinal = tag.checked_sub(1)?;
        let room = self.resident.get(space)?;
        let (id, page) = if let Some(pages) = &room.pages {
            if tag == packed_picking::PREVIEW_TAG {
                let draw = self.placement_preview_draw(space)?;
                return Some(PlacementPick {
                    id: room.placements.packed_pick_rows.as_ref()?.id(ordinal)?,
                    identity: Some((&draw.key, &draw.source)),
                    page: None,
                });
            }
            let (id, page) = pages.packed_pick(ordinal)?;
            (id, Some(page))
        } else {
            (
                room.placements.packed_pick_rows.as_ref()?.id(ordinal)?,
                None,
            )
        };
        Some(PlacementPick {
            id,
            identity: self.keyed_placement_identity(space, id),
            page,
        })
    }

    pub(crate) fn editor_pick_enabled(&self, root: Entity) -> bool {
        self.resident.values().any(|room| {
            room.root == root && room.pages.as_ref().is_some_and(PageRoom::is_authoring)
        })
    }

    pub(crate) fn editor_pick_tags_for_members<'a>(
        &self,
        root: Entity,
        members: impl Iterator<Item = &'a str>,
    ) -> Option<Arc<[u32]>> {
        let room = self.resident.values().find(|room| room.root == root)?;
        room.pages.as_ref()?.editor_pick_tags_for_members(members)
    }

    pub(crate) fn startup_mesh_coverage(
        &self,
        space: &str,
        meshes: &MeshStream,
        physical_meshes: &Query<&Mesh3d>,
        color_lods: &mut Vec<StaticColorRequirement>,
    ) -> StartupMeshCoverage {
        let room = self.resident.get(space);
        let mut slots = BTreeMap::<usize, crate::geometry::StartupMeshSlot>::new();
        if let Some(room) = room {
            let pages = room
                .pages
                .iter()
                .flat_map(|pages| pages.resident.values().flat_map(|page| page.sections()));
            for (draws, preparation) in
                std::iter::once((&room.placements, room.preparation)).chain(pages)
            {
                for (&slot, group) in &draws.mesh_groups {
                    let next = meshes.startup_slot(
                        slot,
                        group.bound,
                        group.draws.iter().map(|&d| {
                            let (entity, cached, _) = draws.assets[d];
                            let physical = physical_meshes.get(entity).ok().map(|mesh| mesh.id());
                            let material = draws.material_lod_draws.get(&d);
                            let lod = draws.static_draws.lod(d);
                            let selection = if let Some(lod) = lod.filter(|_| {
                                group.separate_main_color
                                    && material
                                        .is_none_or(|draw| draw.profile.supports_deferred_color())
                            }) {
                                let color = lod.selected_color();
                                let detail_ready = material.is_none_or(|draw| {
                                    meshes.startup_material_color_satisfies(
                                        slot,
                                        color.map(|lod| lod.mesh).or(cached),
                                        draw.startup_wanted,
                                    )
                                });
                                if color.is_some() || !detail_ready {
                                    color_lods.push(StaticColorRequirement {
                                        owner: entity,
                                        selection: color,
                                        detail_ready,
                                    });
                                }
                                StartupMeshSelection::Separate {
                                    color: color.map(|lod| lod.mesh),
                                    material_lods: material.is_some(),
                                }
                            } else if let Some(material) = material {
                                StartupMeshSelection::Material {
                                    wanted: material.startup_wanted,
                                }
                            } else if let Some(lod) = lod {
                                StartupMeshSelection::Spatial {
                                    pixels: lod.pixels,
                                    visible: lod.color_visible,
                                    shadows: preparation.shadows(),
                                }
                            } else {
                                StartupMeshSelection::Shared
                            };
                            (physical.filter(|id| cached == Some(*id)), selection)
                        }),
                    );
                    if let Some(total) = slots.get_mut(&slot) {
                        if total.bound_handle != next.bound_handle {
                            total.bound_handle = None;
                        }
                        total.draws += next.draws;
                        total.material_lods |= next.material_lods;
                        total.confirmed_draws += next.confirmed_draws;
                        for (level, count) in next.confirmed_draws_by_lod {
                            *total.confirmed_draws_by_lod.entry(level).or_default() += count;
                        }
                    } else {
                        slots.insert(slot, next);
                    }
                }
            }
        }
        // A stale projection or missing physical group cannot make a required slot disappear.
        for slot in meshes.main_slots() {
            slots
                .entry(slot)
                .or_insert_with(|| meshes.startup_slot(slot, None, std::iter::empty()));
        }
        let slots: Vec<_> = slots.into_values().collect();
        let confirmed = slots.iter().filter(|s| s.ready()).count();
        let room_ready = self.ready(space);
        StartupMeshCoverage {
            ready: room_ready && confirmed == slots.len(),
            room_ready,
            required: slots.len(),
            confirmed,
            slots,
        }
    }

    pub(crate) fn startup_static_groups(
        &self,
        space: &str,
    ) -> impl Iterator<Item = (Entity, Option<AssetId<Mesh>>, u32)> + '_ {
        self.resident
            .get(space)
            .into_iter()
            .flat_map(Resident::draw_sets)
            .flat_map(|draws| {
                draws
                    .static_draws
                    .counts
                    .iter()
                    .enumerate()
                    .map(|(i, &count)| {
                        let (entity, mesh, _) = draws.assets[draws.static_draws.start + i];
                        (entity, mesh, count)
                    })
            })
    }

    pub(crate) fn startup_color_pages_published(&self, space: &str) -> bool {
        self.resident.get(space).is_some_and(|room| {
            room.revision == room.requested_revision
                && room
                    .pages
                    .as_ref()
                    .is_none_or(PageRoom::main_color_published)
        })
    }

    pub fn prepare_view(
        &mut self,
        space: &str,
        camera: Entity,
        main: bool,
        reactivated: bool,
        lights: &Query<&DirectionalLight>,
        commands: &mut Commands,
    ) {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.view_preparation").entered();
        let Some(room) = self.resident.get_mut(space) else {
            return;
        };
        let shadows = room.sun.is_some_and(|sun| {
            lights
                .get(sun)
                .expect("published room sun")
                .shadow_maps_enabled
        });
        let view = RoomView { camera, shadows };
        let published_main = main && shadows && room.prepared_view() == Some(view);
        if room.preparation.assign(view, reactivated) {
            // Warm all layouts even if the current pose faces away from them.
            for (entity, _, _) in room.draws() {
                commands.entity(entity).insert(NoFrustumCulling);
            }
        }
        if let Some(pages) = &mut room.pages {
            let warmup = room.sun.filter(|_| published_main);
            for (id, page) in &mut pages.resident {
                let residual = page.assign(view, reactivated).then_some(&page.draws);
                let donor = page.donor.as_mut().and_then(|section| {
                    let was_ready = section.preparation.ready();
                    let assigned = section.preparation.assign(view, reactivated);
                    if was_ready != section.preparation.ready() {
                        self.placement_demand_changes
                            .section_changed(room.root, *id);
                    }
                    assigned.then_some(&section.draws)
                });
                for draws in residual.into_iter().chain(donor) {
                    pages.spatial.changed(*id);
                    self.binding_pages.section_changed(room.root, *id);
                    for (entity, _, _) in draws.draws() {
                        commands
                            .entity(entity)
                            .insert(NoFrustumCulling)
                            .remove::<DirectionalShadowWarmup>();
                    }
                    if let Some(light) = warmup {
                        let first = draws.static_draws.start;
                        let count = draws.static_draws.counts.len();
                        // Each rigid batch owns a conservative aggregate at its identity transform.
                        for &(entity, _, _) in &draws.assets[first..first + count] {
                            commands.entity(entity).insert(DirectionalShadowWarmup(
                                DirectionalShadowView { camera, light },
                            ));
                        }
                    }
                }
            }
        }
    }

    pub fn resident_names(&self) -> impl Iterator<Item = &str> {
        self.resident.keys().map(String::as_str)
    }

    fn has_placement_pages(&self, space: &str) -> bool {
        self.resident
            .get(space)
            .is_some_and(|room| room.pages.is_some())
    }

    /// Pinned data for a worker building geometry for this room generation.
    pub(crate) fn placement_page_source(
        &self,
        space: &str,
    ) -> Option<(Entity, &Arc<PlacementPages>)> {
        let room = self.resident.get(space)?;
        Some((room.root, room.pages.as_ref()?.packed_source()?))
    }

    /// Consume the verified room set once, before a room worker can observe it.
    pub(crate) fn install_effective_placements(
        &mut self,
        world: &Arc<mundus_world::NativeWorld>,
        cut: StartupPlacementCut,
    ) -> Result<(), String> {
        if self.effective_placements.is_some()
            || self.requested != 0
            || self.inflight.is_some()
            || !self.resident.is_empty()
        {
            return Err("effective placements must be installed once before streaming".into());
        }
        if !Arc::ptr_eq(&self.vfs, &cut.vfs) || !Arc::ptr_eq(world, &cut.world) {
            return Err("effective placements belong to another startup mount cut or world".into());
        }
        self.effective_placements = Some(cut.rooms);
        self.keyed_placements = cut.keyed;
        self.placement_lookup_session = Arc::default();
        Ok(())
    }

    pub(crate) fn keyed_placement_identity(
        &self,
        room: &str,
        id: &str,
    ) -> Option<(&mundus_records::PlacementKey, &mundus_records::PackageId)> {
        let (key, provider) = self
            .keyed_placements
            .as_ref()?
            .identities_by_id
            .get(room)?
            .get(id)?;
        Some((key, provider))
    }

    pub(crate) fn selected_placement_source(
        &self,
        space: &str,
    ) -> Option<(&Arc<PlacementPages>, [u8; 32])> {
        self.effective_placements
            .as_ref()?
            .get(space)
            .map(EffectivePlacementSource::source)
    }

    pub(crate) fn is_selected_placement_source(
        &self,
        space: &str,
        pages: &Arc<PlacementPages>,
        authority: [u8; 32],
    ) -> bool {
        self.selected_placement_source(space)
            .is_some_and(|(selected, current)| Arc::ptr_eq(selected, pages) && current == authority)
    }

    /// A selected room may use legacy products only for its exact sealed
    /// source with an equivalent index. Unselected rooms use ordinary VFS checks.
    pub(crate) fn accepts_legacy_placement_index(
        &self,
        space: &str,
        mounted: &Arc<PlacementPages>,
    ) -> bool {
        self.effective_placements
            .as_ref()
            .and_then(|rooms| rooms.get(space))
            .is_none_or(|selected| {
                Arc::ptr_eq(mounted, &selected.pages) && selected.legacy_index_matches
            })
    }

    /// Only the exact currently published room snapshot can issue this authority.
    pub(crate) fn mounted_placement_authority(&self, space: &str) -> Option<[u8; 32]> {
        let (_, mounted) = self.placement_page_source(space)?;
        let (selected, authority) = self.selected_placement_source(space)?;
        Arc::ptr_eq(mounted, selected).then_some(authority)
    }

    pub(crate) fn has_skinned_rooms(&self) -> bool {
        self.resident.values().any(|room| room.pose_bytes() > 0)
    }

    fn resident_pose_bytes(&self) -> u128 {
        self.resident
            .values()
            .map(|r| u128::from(r.pose_bytes()))
            .sum()
    }

    fn available_pose_bytes(&self) -> u128 {
        let retiring: u128 = self
            .retiring_skins
            .iter()
            .map(|r| u128::from(r.bytes))
            .sum();
        u128::from(self.skin_settings.pose_bytes)
            .saturating_sub(self.resident_pose_bytes() + retiring)
    }

    fn release_room(&mut self, name: &str, room: Resident, commands: &mut Commands) {
        self.skin_installs.release(name);
        if let Some(pages) = &room.pages {
            pages.record_room_release(name, room.root);
        }
        for page in room.draw_sets() {
            self.release_draw_set(name, page, commands);
        }
        commands.entity(room.root).despawn();
    }

    fn release_placement_page(
        &mut self,
        name: &str,
        id: PlacementPageId,
        draws: &PlacementDraws,
        commands: &mut Commands,
    ) {
        self.skin_installs.release_page(name, id);
        self.release_draw_set(name, draws, commands);
        commands.entity(draws.root).despawn();
    }

    pub(crate) fn can_avoid_forest_stock(
        &self,
        space: &str,
        room: Entity,
        cell: [i128; 2],
    ) -> bool {
        self.resident.get(space).is_some_and(|current| {
            current.root == room
                && current
                    .pages
                    .as_ref()
                    .is_some_and(|pages| pages.can_avoid_forest_stock(cell))
        })
    }

    pub(crate) fn acknowledge_packed_donors(
        &mut self,
        room: Entity,
        incumbent: std::num::NonZeroU64,
        roots: impl IntoIterator<Item = (PlacementPageId, Entity)>,
    ) {
        let Some(pages) = self
            .resident
            .values_mut()
            .find(|resident| resident.root == room)
            .and_then(|resident| resident.pages.as_mut())
        else {
            return;
        };
        for (id, root) in roots {
            if let Some(donor) = pages
                .resident
                .get_mut(&id)
                .and_then(|page| page.donor.as_mut())
                && donor.draws.root == root
                && donor.protected_by == Some(incumbent)
            {
                donor.protected_by = None;
            }
        }
    }

    fn release_draw_set(&mut self, name: &str, page: &PlacementDraws, commands: &mut Commands) {
        self.binding_pages.release(page);
        self.retired_detail_offers
            .extend_from_slice(&page.detail_offers);
        if let Some(trace) = &mut self.draw_lod_trace
            && !page.static_draws.lods.is_empty()
        {
            trace.releases.push((name.to_owned(), page.root));
        }
        page.log_batches("release", name);
        if page.pose_bytes != 0 {
            let draws: Vec<_> = page
                .mesh_groups
                .values()
                .filter_map(|g| Some(&g.draws[..g.installed_skins?]))
                .flatten()
                .map(|&i| page.assets[i].0)
                .collect();
            if !draws.is_empty() {
                self.retiring_skins.push(RetiringSkins {
                    bytes: page.pose_bytes,
                    draws,
                });
            }
        }
        if let Some(root) = page.skinned_root {
            commands.entity(root).despawn();
        }
    }

    fn withdraw_retired_detail_offers(&mut self, geometry: &mut MeshStream) {
        for (_, tier, savings) in self.retired_detail_offers.drain(..) {
            geometry.withdraw_main_detail(tier, savings);
        }
    }

    fn acknowledge_skin_release(&mut self, registered: impl Fn(Entity) -> bool) {
        self.retiring_skins
            .retain(|room| room.draws.iter().copied().any(&registered));
    }
    pub fn first_texture(&self, space: &str) -> Option<(usize, SubjectBounds)> {
        let room = self.resident.get(space)?;
        room.draw_sets().find_map(|draws| {
            let first = draws
                .texture_bindings
                .iter()
                .find(|b| b.role == TextureFormat::BaseColorSrgb)?;
            Some((first.slot, draws.index.subject(first.ordinal).bounds))
        })
    }

    pub(crate) fn texture_bindings(
        &self,
    ) -> impl Iterator<Item = (&str, usize, TextureFormat, AssetId<StandardMaterial>)> {
        self.resident.iter().flat_map(|(name, room)| {
            room.draw_sets().flat_map(move |draws| {
                draws
                    .texture_bindings
                    .iter()
                    .map(move |b| (name.as_str(), b.slot, b.role, b.material))
            })
        })
    }

    pub(crate) fn texture_binding_revision(&self) -> u64 {
        self.placement_revision
    }

    pub(crate) fn placement_draws(
        &self,
        space: &str,
    ) -> impl Iterator<Item = RenderDrawAsset> + '_ {
        self.resident
            .get(space)
            .into_iter()
            .flat_map(Resident::draw_sets)
            .flat_map(PlacementDraws::draws)
    }

    /// Optional capture evidence. Primitive geometry is shared by base slot;
    /// use its existing mesh handle to find a resident draw without adding a
    /// placement identity or a per-primitive runtime index.
    pub(crate) fn primitive_material_draw(
        &self,
        space: &str,
        base: usize,
    ) -> Option<(Entity, AssetId<Mesh>, AssetId<StandardMaterial>)> {
        let geometry =
            Handle::<Mesh>::Strong(self.placement_assets.primitives.get(&base)?.upgrade()?);
        self.placement_draws(space)
            .find_map(|(entity, mesh, material)| {
                (mesh == Some(geometry.id())).then(|| (entity, geometry.id(), material.typed()))
            })
    }

    pub(crate) fn forest_texture_bindings(
        &mut self,
        slot: usize,
    ) -> impl Iterator<Item = (TextureFormat, AssetId<StandardMaterial>)> {
        self.placement_assets
            .forest_materials
            .get_mut(&slot)
            .into_iter()
            .flat_map(|materials| {
                materials.retain(|_, (_, handle)| handle.strong_count() != 0);
                materials.iter().map(|(&id, (role, _))| (*role, id))
            })
    }

    pub(crate) fn has_forest_texture_binding(&self, slot: usize) -> bool {
        self.placement_assets
            .forest_materials
            .get(&slot)
            .is_some_and(|materials| {
                materials
                    .values()
                    .any(|(_, handle)| handle.strong_count() != 0)
            })
    }

    /// Current installed source and binding revision for the main room's texture owners.
    pub(crate) fn texture_retention_owner(&self, space: &str) -> Option<(Entity, u64, u64)> {
        let room = self.resident.get(space)?;
        (room.revision == room.requested_revision).then_some((
            room.root,
            room.revision,
            self.placement_revision,
        ))
    }

    pub fn mesh_bounds(&self, space: &str, id: &str) -> Option<SubjectBounds> {
        let room = self.resident.get(space)?;
        room.draw_sets().find_map(|draws| {
            let p = draws.mesh_placements.iter().find(|p| p.record.id == id)?;
            Some(draws.index.placement_bounds(p.ordinal))
        })
    }

    pub(crate) fn mesh_placement(&self, space: &str, id: &str) -> Option<BoundPlacement<'_>> {
        self.mesh_placement_part(space, id, 0)
    }

    pub(crate) fn mesh_placement_part(
        &self,
        space: &str,
        id: &str,
        part: usize,
    ) -> Option<BoundPlacement<'_>> {
        self.find_mesh_placement(space, |placement, index| {
            placement.record.id == id && index.draw_part(placement.subject).1 == part
        })
    }

    pub(crate) fn mesh_placement_named_slot(
        &self,
        space: &str,
        id: &str,
        name: &str,
        world: &mundus_world::NativeWorld,
    ) -> Option<BoundPlacement<'_>> {
        self.find_mesh_placement(space, |placement, index| {
            placement.record.id == id
                && world.base_slot(&placement.record.base).and_then(|base| {
                    world.draw_slot_name(base, index.draw_part(placement.subject).1)
                }) == Some(name)
        })
    }

    pub(crate) fn mesh_placement_for_base(
        &self,
        space: &str,
        base: &str,
    ) -> Option<BoundPlacement<'_>> {
        self.find_mesh_placement(space, |placement, _| placement.record.base == base)
    }

    fn find_mesh_placement(
        &self,
        space: &str,
        matches: impl Fn(&MeshPlacement, &PlacementIndex) -> bool,
    ) -> Option<BoundPlacement<'_>> {
        let room = self.resident.get(space)?;
        let (draws, index) = room.draw_sets().find_map(|draws| {
            let index = draws
                .mesh_placements
                .iter()
                .position(|p| matches(p, &draws.index))?;
            Some((draws, index))
        })?;
        Self::bound_mesh_placement(draws, index)
    }

    /// Resolve from one specified resident page. The fixture's placement ID
    /// and physical draw still have to match the current installed source.
    pub(crate) fn bound_mesh_placement_in_page(
        &self,
        space: &str,
        page: PlacementPageId,
        id: &str,
    ) -> Option<BoundPlacement<'_>> {
        let room = self.resident.get(space)?;
        if room.revision != room.requested_revision {
            return None;
        }
        let draws = &room.pages.as_ref()?.resident.get(&page)?.draws;
        let index = draws
            .mesh_placements
            .iter()
            .position(|p| p.record.id == id)?;
        Self::bound_mesh_placement(draws, index)
    }

    fn bound_mesh_placement(draws: &PlacementDraws, index: usize) -> Option<BoundPlacement<'_>> {
        let p = &draws.mesh_placements[index];
        let (entity, mesh, material) = draws.assets[p.draw];
        let batches = &draws.static_draws;
        let member = p
            .draw
            .checked_sub(batches.start)
            .filter(|&i| i < batches.counts.len())
            // The route probes only the three canonical courtyard mesh placements.
            // The worker and this list both preserve authored order within each draw.
            .map(|_| {
                draws.mesh_placements[..index]
                    .iter()
                    .filter(|other| other.draw == p.draw)
                    .count()
            });
        Some(BoundPlacement {
            record: &p.record,
            ordinal: p.ordinal,
            entity,
            mesh: mesh?,
            material,
            member,
            lod_pixels: draws.lod_pixels(p.draw),
        })
    }

    #[cfg(test)]
    pub fn bind_geometry(
        &mut self,
        geometry: &mut MeshStream,
        projected: &PlacementDemand,
        textures: Option<&TextureStream>,
        commands: &mut Commands,
    ) -> io::Result<()> {
        self.bind_geometry_timed(geometry, projected, textures, commands, Instant::now)
    }

    #[cfg(test)]
    fn bind_geometry_timed(
        &mut self,
        geometry: &mut MeshStream,
        projected: &PlacementDemand,
        textures: Option<&TextureStream>,
        commands: &mut Commands,
        clock: impl FnMut() -> Instant,
    ) -> io::Result<()> {
        self.bind_geometry_with_color(
            geometry,
            projected,
            textures,
            commands,
            None,
            StreamingPhase::Gameplay,
            clock,
        )
    }

    pub(crate) fn bind_geometry_with_color(
        &mut self,
        geometry: &mut MeshStream,
        projected: &PlacementDemand,
        textures: Option<&TextureStream>,
        commands: &mut Commands,
        mut color_lods: Option<&mut StaticColorLods>,
        phase: StreamingPhase,
        clock: impl FnMut() -> Instant,
    ) -> io::Result<()> {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.geometry.bind").entered();
        self.withdraw_retired_detail_offers(geometry);
        let mut budget = crate::frame_budget::FrameBudget::new(
            phase.allowance(Duration::from_micros(
                self.skin_settings.install_budget_us.get(),
            )),
            clock,
        );
        self.skin_installs.run(&mut budget, |name, page, slot| {
            use crate::skin::InstallStep;
            let Some((_, mesh)) = geometry.selected(slot) else {
                return InstallStep::WaitingForMesh;
            };
            let prepared = geometry
                .selected_skin(slot)
                .expect("validated weighted mesh has a prepared rig");
            let resident = self.resident.get_mut(name).expect("admitted skin group");
            let owner = resident.root;
            let room = match page {
                Some(id) => {
                    &mut resident
                        .pages
                        .as_mut()
                        .expect("paged skin owner")
                        .resident
                        .get_mut(&id)
                        .expect("admitted skin page")
                        .draws
                }
                None => &mut resident.placements,
            };
            let group = room
                .mesh_groups
                .get_mut(&slot)
                .expect("admitted skin group");
            let cursor = group.installed_skins.as_mut().expect("weighted group");
            let placement = &room.mesh_placements[group.members[*cursor]];
            let (entity, current, _) = &mut room.assets[placement.draw];
            if *current != Some(mesh.id()) {
                room.ray_watch.invalidate();
                room.mesh_binding_revision += 1;
            }
            let phase = prepared.rig.phase_seconds(name, &placement.record.id);
            crate::skin::install(commands, *entity, mesh, prepared, phase, self.skin_seconds);
            *current = Some(mesh.id());
            *cursor += 1;
            if *cursor == group.members.len() {
                if let Some(id) = page {
                    self.binding_pages.section_changed(owner, id);
                }
                InstallStep::Finished
            } else {
                InstallStep::More
            }
        });
        if let Some(trace) = &mut self.draw_lod_trace {
            trace.release(geometry.frame())?;
        }
        let forest =
            projected.forest_for_binding(forest_projection::ForestProjectionPass::Main, self);
        let trace_visits = demand::trace_forest_visits();
        let footprint_trace = projected.trace_footprint_enabled();
        let report_work = bevy::log::tracing::enabled!(target: "mundus_viewer::stream::binding_work", bevy::log::Level::DEBUG);
        let work_started = report_work.then(Instant::now);
        let trace_counts = trace_visits || footprint_trace || report_work;
        let mut visits = projected.visits;
        let before_visits = visits;
        let mut draw_sets = 0;
        let mut changed_draw_sets = 0;
        let mut changed_bindings = 0;
        let mut binding_work = BindingWork::new(report_work);
        let mut skipped_draw_sets = 0;
        let mut indexed = false;
        let mut visited_pages = 0;
        let mut page_work = BTreeSet::new();
        let mut trace_reservations = None;
        // Store the choices needed for this pass. Pages still own their
        // installed bindings, and unchanged slots are sampled on demand.
        self.slot_bindings.clear();
        let materials = self.placement_assets.lod_material_readiness(textures);
        let slot_snapshots =
            self.binding_wakeups
                .collect(projected, geometry, materials, &mut self.slot_bindings);
        geometry.clear_binding_changes();
        let draw_sets_started = report_work.then(Instant::now);
        #[cfg(feature = "tracy")]
        let draw_sets_span = info_span!("streaming.geometry.binding_draw_sets").entered();
        let track_pages = self.static_mesh_batch_spatial_lod
            && self.resident.len() == 1
            && self.resident.contains_key(projected.binding_space());
        let index_pages = track_pages && projected.uses_radial_demand();
        if !track_pages {
            self.binding_pages.clear();
        }
        for (name, room) in &mut self.resident {
            let before = room.placements.mesh_binding_revision;
            let separate_main_color =
                room.preparation.ready() && projected.binding_views().is_some();
            bind_draw_geometry(
                name,
                &mut room.placements,
                &mut room.preparation,
                geometry,
                &mut self.slot_bindings,
                projected,
                materials,
                commands,
                &mut self.draw_lod_trace,
                &mut trace_reservations,
                None,
                None,
                color_lods.as_deref_mut(),
                separate_main_color,
                &mut binding_work,
                trace_counts,
                &mut visits,
            )?;
            if report_work {
                let changed = room.placements.mesh_binding_revision - before;
                draw_sets += 1;
                changed_draw_sets += usize::from(changed != 0);
                changed_bindings += changed;
            }
            if let Some(pages) = &mut room.pages {
                let separate_main_color = pages.main_ready_once
                    && projected.is_main_space(name)
                    && projected.binding_views().is_some();
                indexed = index_pages
                    && self.binding_pages.collect(
                        room.root,
                        pages,
                        projected,
                        forest.as_ref(),
                        &self.binding_wakeups,
                        separate_main_color && color_lods.is_some(),
                        &mut page_work,
                    );
                let mut bind_page = |id, page: &mut placement_pages::PageDraws| -> io::Result<()> {
                    visited_pages += usize::from(report_work);
                    let residual_root = page.draws.root;
                    for (draws, preparation) in page.sections_mut() {
                        // Staged donors prepare their own backing while the regional
                        // representation continues supplying main color.
                        let donor = draws.root != residual_root;
                        let was_ready = preparation.ready();
                        let can_project = !donor || was_ready;
                        let residual = forest
                            .as_ref()
                            .filter(|_| can_project && projected.is_main_space(name))
                            .and_then(|cut| cut.page_binding(id, draws.root));
                        let before = footprint_trace.then(|| visits);
                        let before_bindings = draws.mesh_binding_revision;
                        let visited = bind_draw_geometry(
                            name,
                            draws,
                            preparation,
                            geometry,
                            &mut self.slot_bindings,
                            projected,
                            materials,
                            commands,
                            &mut self.draw_lod_trace,
                            &mut trace_reservations,
                            residual,
                            Some(&self.binding_wakeups),
                            color_lods.as_deref_mut(),
                            separate_main_color,
                            &mut binding_work,
                            trace_counts,
                            &mut visits,
                        )?;
                        if donor && was_ready != preparation.ready() {
                            self.placement_demand_changes.section_changed(room.root, id);
                        }
                        if report_work {
                            let changed = draws.mesh_binding_revision - before_bindings;
                            draw_sets += usize::from(visited);
                            skipped_draw_sets += usize::from(!visited);
                            changed_draw_sets += usize::from(changed != 0);
                            changed_bindings += changed;
                        }
                        if let Some(before) = before
                            && projected.is_main_space(name)
                            && let Some(receipt) = projected.trace_page(
                                forest_projection::ForestProjectionPass::Main,
                                id,
                                draws.root,
                                forest.as_ref().filter(|_| residual.is_some()),
                            )
                        {
                            let original = draws.assets.len();
                            receipt.binding(
                                original,
                                residual.map_or(original, |(page, _)| page.draws.len()),
                                before,
                                visits,
                            );
                        }
                    }
                    Ok(())
                };
                if indexed {
                    while let Some(id) = page_work.pop_first() {
                        if let Some(page) = pages.resident.get_mut(&id) {
                            bind_page(id, page)?;
                            self.binding_pages.observe(id, page);
                        }
                    }
                } else {
                    if track_pages {
                        self.binding_pages.suspend();
                        self.binding_pages.register_pending(room.root, pages, None);
                    }
                    for (&id, page) in &mut pages.resident {
                        bind_page(id, page)?;
                    }
                }
            }
        }
        #[cfg(feature = "tracy")]
        drop(draw_sets_span);
        let draw_sets_elapsed = draw_sets_started.map(|started| started.elapsed());
        self.slot_bindings.clear();
        if let Some(started) = work_started {
            let BindingWork {
                timings,
                groups,
                heading_groups,
                hidden_color_groups,
                radial_color_groups,
                radial_threshold_groups,
                radial_threshold_forest_groups,
                radial_threshold_material_groups,
                radial_threshold_singleton_groups,
                radial_threshold_early_groups,
                radial_threshold_reused_groups,
                radial_threshold_reused_draws,
                radial_threshold_scanned_draws,
                color_selections: changed_color_lods,
                material_draws,
                spatial_lod_groups,
                spatial_candidates,
                spatial_material_checks,
                spatial_draws,
                shared_draws,
                component_commands,
                detail_offers,
                ..
            } = binding_work;
            let timings = timings.unwrap_or_default();
            debug!(target: "mundus_viewer::stream::binding_work", frame = projected.application_frame,
                geometry_frame = geometry.frame(), slot_snapshots, indexed, visited_pages,
                candidate_draw_sets = draw_sets + skipped_draw_sets, draw_sets, skipped_draw_sets,
                groups, heading_groups, hidden_color_groups, radial_color_groups, changed_draw_sets,
                radial_threshold_groups, radial_threshold_forest_groups,
                radial_threshold_material_groups, radial_threshold_singleton_groups,
                radial_threshold_early_groups,
                radial_threshold_reused_groups, radial_threshold_reused_draws, radial_threshold_scanned_draws,
                changed_bindings, changed_color_lods, detail_offers,
                binding_us = started.elapsed().as_micros() as u64,
                draw_sets_us = draw_sets_elapsed.unwrap_or_default().as_micros() as u64,
                candidate_eligibility_us = timings.candidate_eligibility.as_micros() as u64,
                selection_us = timings.selection.as_micros() as u64,
                material_draws, spatial_lod_groups, spatial_candidates, spatial_material_checks,
                spatial_draws, shared_draws, component_commands,
                shared = visits.shared_binding_draws - before_visits.shared_binding_draws,
                main_original = visits.main_original_binding_draws - before_visits.main_original_binding_draws,
                main_residual = visits.main_residual_binding_draws - before_visits.main_residual_binding_draws,
                "placement binding pass");
        }
        if let Some(trace) = &mut self.draw_lod_trace {
            trace.flush()?;
        }
        if trace_visits {
            let reflected_sparse = projected
                .forest_for_binding(forest_projection::ForestProjectionPass::Reflected, self)
                .is_some();
            info!(
                frame = projected.application_frame,
                geometry_frame = geometry.frame(),
                sparse = forest.is_some(),
                ?visits,
                reflected_sparse,
                "forest main Update visits"
            );
        }
        Ok(())
    }

    pub(crate) fn restore_main_geometry(
        &mut self,
        released: &BTreeSet<(Entity, PlacementPageId)>,
        geometry: &mut MeshStream,
        projected: &PlacementDemand,
        textures: Option<&TextureStream>,
        commands: &mut Commands,
        mut color_lods: Option<&mut StaticColorLods>,
    ) -> io::Result<()> {
        if released.is_empty() {
            return Ok(());
        }
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.geometry.restore_pages").entered();
        let forest =
            projected.forest_for_binding(forest_projection::ForestProjectionPass::Main, self);
        let Some((name, room)) = self
            .resident
            .iter_mut()
            .find(|(name, _)| projected.is_main_space(name))
        else {
            return Ok(());
        };
        let Some(pages) = &mut room.pages else {
            return Ok(());
        };
        let separate_main_color = pages.main_ready_once && projected.binding_views().is_some();
        let materials = self.placement_assets.lod_material_readiness(textures);
        let trace_visits = demand::trace_forest_visits() || projected.trace_footprint_enabled();
        let mut visits = projected.visits;
        let report_work = bevy::log::tracing::enabled!(target: "mundus_viewer::stream::binding_work", bevy::log::Level::DEBUG);
        let mut work = BindingWork::new(report_work);
        let mut trace_reservations = None;
        let mut rebound = 0;
        for &(owner, id) in released {
            if owner != room.root {
                continue;
            }
            let Some(page) = pages.resident.get_mut(&id) else {
                continue;
            };
            let residual_root = page.draws.root;
            for (draws, preparation) in page.sections_mut() {
                if draws.forest_projection.is_none() {
                    continue;
                }
                let before = visits;
                let residual = forest
                    .as_ref()
                    .and_then(|cut| cut.page_binding(id, draws.root));
                let was_ready = preparation.ready();
                rebound += usize::from(bind_draw_geometry(
                    name,
                    draws,
                    preparation,
                    geometry,
                    &mut self.slot_bindings,
                    projected,
                    materials,
                    commands,
                    &mut self.draw_lod_trace,
                    &mut trace_reservations,
                    residual,
                    Some(&self.binding_wakeups),
                    color_lods.as_deref_mut(),
                    separate_main_color,
                    &mut work,
                    trace_visits,
                    &mut visits,
                )?);
                if draws.root != residual_root && was_ready != preparation.ready() {
                    self.placement_demand_changes.section_changed(owner, id);
                }
                if let Some(receipt) = projected.trace_page(
                    forest_projection::ForestProjectionPass::Main,
                    id,
                    draws.root,
                    forest.as_ref().filter(|_| residual.is_some()),
                ) {
                    let original = draws.assets.len();
                    receipt.binding(
                        original,
                        residual.map_or(original, |(page, _)| page.draws.len()),
                        before,
                        visits,
                    );
                }
            }
            self.binding_pages.observe(id, page);
        }
        self.slot_bindings.clear();
        debug!(target: "mundus_viewer::stream::binding_work", frame = projected.application_frame,
            geometry_frame = geometry.frame(), released = released.len(), rebound, groups = work.groups,
            spatial_lod_groups = work.spatial_lod_groups, spatial_candidates = work.spatial_candidates,
            spatial_material_checks = work.spatial_material_checks, detail_offers = work.detail_offers,
            component_commands = work.component_commands, "restored main geometry pages");
        if let Some(trace) = &mut self.draw_lod_trace {
            trace.flush()?;
        }
        Ok(())
    }

    pub(crate) fn terrain_rooms(
        &self,
    ) -> impl Iterator<Item = (&str, Entity, u64, &Arc<crate::terrain::PageSource>)> {
        self.resident.iter().filter_map(|(name, room)| {
            Some((
                name.as_str(),
                room.root,
                room.revision,
                room.terrain.as_ref()?,
            ))
        })
    }

    pub(crate) fn install_package_terrain(
        &mut self,
        rooms: BTreeMap<String, crate::terrain::PackageTerrainBinding>,
    ) {
        self.package_terrain = rooms;
    }

    pub(crate) fn package_terrain(
        &self,
        space: &str,
    ) -> Option<&crate::terrain::PackageTerrainRoom> {
        match self.package_terrain.get(space)? {
            crate::terrain::PackageTerrainBinding::Prepared(room) => Some(room),
            crate::terrain::PackageTerrainBinding::Removed => None,
        }
    }

    pub(crate) fn mounted_assets(&self) -> &Vfs {
        &self.vfs
    }

    pub(crate) fn owns_terrain(
        &self,
        space: &str,
        root: Entity,
        revision: u64,
        source: &Arc<crate::terrain::PageSource>,
    ) -> bool {
        self.resident.get(space).is_some_and(|room| {
            room.root == root
                && room.revision == revision
                && room
                    .terrain
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, source))
        })
    }

    pub(crate) fn bind_coarse(
        &mut self,
        space: &str,
        entity: Entity,
        mesh: AssetId<Mesh>,
        material: UntypedAssetId,
    ) -> bool {
        let room = self.resident.get_mut(space).expect("current terrain room");
        room.terrain_draws
            .insert(entity, (entity, Some(mesh), material));
        !room.preparation.ready()
    }

    pub(crate) fn unbind_coarse(&mut self, space: &str, entity: Entity) {
        let room = self.resident.get_mut(space).expect("current terrain room");
        room.terrain_draws.remove(&entity);
    }

    pub(crate) fn bind_terrain_lod(
        &mut self,
        space: &str,
        entity: Entity,
        mesh: AssetId<Mesh>,
        material: UntypedAssetId,
    ) {
        let draw = self
            .resident
            .get_mut(space)
            .expect("current terrain room")
            .terrain_draws
            .get_mut(&entity)
            .expect("bound terrain page");
        *draw = (entity, Some(mesh), material);
    }

    pub(crate) fn terrain_revealed(&self, space: &str, root: Entity) -> bool {
        self.resident.get(space).is_some_and(|room| {
            room.root == root && room.terrain_display == TerrainDisplay::Visible
        })
    }

    pub(crate) fn reset_terrain_device(&mut self, space: &str, root: Entity) {
        if let Some(room) = self.resident.get_mut(space).filter(|r| r.root == root) {
            room.terrain_draws.clear();
            room.coverage_ready = false;
            room.terrain_display = TerrainDisplay::Waiting;
            room.preparation = Preparation::Unassigned;
        }
    }

    pub(crate) fn set_coverage(&mut self, space: &str, covered: bool) {
        self.resident
            .get_mut(space)
            .expect("current terrain room")
            .coverage_ready = covered;
    }

    pub(crate) fn covered_pose(
        &self,
        terrain: &crate::terrain::TerrainStream,
        space: &str,
        pose: mundus_world::Pose,
    ) -> bool {
        self.resident.get(space).is_some_and(|r| {
            r.revision == r.requested_revision
                && (r.terrain.is_none()
                    || terrain.covered_at(space, r.root, pose.translation.into()))
                && r.pages
                    .as_ref()
                    .is_none_or(|pages| pages.covered_pose(pose))
        })
    }

    pub(crate) fn placements_cover_motion_pose(
        &self,
        space: &str,
        pose: mundus_world::Pose,
    ) -> bool {
        self.resident.get(space).is_none_or(|room| {
            room.pages.as_ref().is_none_or(|pages| {
                room.revision == room.requested_revision && pages.covered_motion_pose(pose)
            })
        })
    }

    pub(crate) fn missing_placement_coverage(
        &self,
        space: &str,
        pose: mundus_world::Pose,
    ) -> Result<MissingPlacementPages, PlacementCoverageBlocker> {
        let Some((room, pages)) = self
            .resident
            .get(space)
            .and_then(|room| room.pages.as_ref().map(|pages| (room, pages)))
        else {
            return Ok(MissingPlacementPages::new());
        };
        if room.revision != room.requested_revision {
            return Err(PlacementCoverageBlocker::RoomRevision);
        }
        pages.missing_motion_coverage(pose)
    }

    pub(crate) fn request_placement_step(
        &mut self,
        main: (&str, mundus_world::Pose),
        portal: Option<(&str, mundus_world::Pose)>,
    ) {
        if self
            .resident
            .get(main.0)
            .is_none_or(|room| room.pages.is_none())
            && portal.is_none_or(|(name, _)| {
                self.resident
                    .get(name)
                    .is_none_or(|room| room.pages.is_none())
            })
        {
            return;
        }
        self.placement_step = Some((
            main.0.to_owned(),
            main.1,
            portal.map(|(space, eye)| (space.to_owned(), eye)),
        ));
    }

    #[cfg(test)]
    pub(crate) fn mark_test_view_ready(&mut self, space: &str) {
        self.aperture_ready = true;
        let room = self.resident.get_mut(space).unwrap();
        room.coverage_ready = true;
        room.preparation = Preparation::Ready(RoomView {
            camera: Entity::PLACEHOLDER,
            shadows: false,
        });
    }

    #[cfg(test)]
    pub(crate) fn terrain_draw_count(&self, space: &str) -> usize {
        self.resident[space].terrain_draws.len()
    }

    #[cfg(test)]
    pub(crate) fn register_test_terrain(
        &mut self,
        name: &str,
        root: Entity,
        source: Arc<crate::terrain::PageSource>,
    ) {
        self.resident.insert(
            name.to_owned(),
            Resident {
                mounted_skin: None,
                terrain: Some(source),
                terrain_draws: default(),
                water_draws: default(),
                coverage_ready: false,
                terrain_display: TerrainDisplay::Waiting,
                ray_spot: None,
                sun: None,
                root,
                layer: 1,
                revision: self.revision,
                requested_revision: self.revision,
                sun_updates: default(),
                sun_revision: 0,
                managed_spots: None,
                terrain_revision: 0,
                preparation: Preparation::default(),
                placements: PlacementDraws::empty(root),
                pages: None,
                direct_surface_bases: default(),
            },
        );
    }

    pub fn loading(&self) -> Option<&str> {
        self.inflight
            .as_ref()
            .map(|l| l.space.as_str())
            .or_else(|| self.page_work.loading())
    }

    pub fn layers(&self, space: &str) -> RenderLayers {
        self.resident
            .get(space)
            .map_or_else(RenderLayers::none, |room| RenderLayers::layer(room.layer))
    }

    pub(crate) fn main_display_layers(
        &mut self,
        space: &str,
        terrain: &crate::terrain::TerrainStream,
        commands: &mut Commands,
    ) -> RenderLayers {
        let Some(room) = self.resident.get_mut(space) else {
            return RenderLayers::none();
        };
        let layers = RenderLayers::layer(room.layer);
        if room.terrain.is_none() {
            return layers;
        }
        // A returning portal room may have fallen back to a root while it was
        // auxiliary. Its previous main-view promotion cannot certify this eye.
        if room.terrain_display == TerrainDisplay::Visible
            && terrain.was_auxiliary(space, room.root)
        {
            room.terrain_display = TerrainDisplay::Waiting;
            room.preparation = Preparation::Unassigned;
            let preview = layers.clone().with(terrain_preview_layer(room.layer));
            for entity in room.terrain_draws.keys().copied().chain(room.sun) {
                commands.entity(entity).insert(preview.clone());
            }
        }
        let preview = terrain_preview_layer(room.layer);
        match room.terrain_display {
            TerrainDisplay::Waiting => {
                if room
                    .terrain_display
                    .publish_preview(terrain.initial_cover_available(space, room.root))
                {
                    layers.with(preview)
                } else {
                    // Keep the sun and any confirmed terrain on the preview
                    // layer while the initial room cover is being published.
                    RenderLayers::layer(preview)
                }
            }
            TerrainDisplay::Preview => layers.with(preview),
            TerrainDisplay::Prepared if !terrain.initial_near_visible(space, room.root) => {
                // The camera can move into an unprepared near window while
                // extraction is acknowledging the previous window. Keep the
                // already published overview and room layers visible.
                room.terrain_display = TerrainDisplay::Preview;
                layers.with(preview)
            }
            TerrainDisplay::Prepared => {
                for entity in room.terrain_draws.keys().copied().chain(room.sun) {
                    commands.entity(entity).insert(layers.clone());
                }
                room.terrain_display = TerrainDisplay::Visible;
                info!(space, "main view revealed with initial terrain cover");
                layers
            }
            TerrainDisplay::Visible => layers,
        }
    }

    pub(crate) fn terrain_layers(&self, space: &str) -> RenderLayers {
        self.resident
            .get(space)
            .map_or_else(RenderLayers::none, |room| {
                let layers = RenderLayers::layer(room.layer);
                if room.terrain_display == TerrainDisplay::Visible {
                    layers
                } else {
                    layers.with(terrain_preview_layer(room.layer))
                }
            })
    }

    fn layer_for_publish(&self, space: &str) -> Option<usize> {
        if let Some(room) = self.resident.get(space) {
            return Some(room.layer);
        }
        ROOM_LAYERS
            .into_iter()
            .find(|layer| self.resident.values().all(|room| room.layer != *layer))
    }

    pub(crate) fn forest_host_headroom(&self) -> u64 {
        self.model_host_account
            .as_ref()
            .map_or(0, |account| account.host_headroom(0, false))
    }

    pub(crate) fn forest_model_fits(&self, gpu: u64, host: u64) -> bool {
        self.static_mesh_batch
            && (gpu == 0 || self.model_page_budget.is_some())
            && self
                .model_host_account
                .as_ref()
                .is_some_and(|account| account.model_admission_fits(gpu, host))
    }

    pub(crate) fn forest_model_shortfall_with_standby(
        &self,
        gpu: u64,
        host: u64,
        dormant_host: u64,
    ) -> (u64, u64) {
        if (gpu != 0 || host != 0)
            && (!self.static_mesh_batch || (gpu != 0 && self.model_page_budget.is_none()))
        {
            return (0, 0);
        }
        self.model_host_account.as_ref().map_or((0, 0), |account| {
            account.model_admission_shortfall(gpu, host, dormant_host)
        })
    }

    fn static_batch_capacity(&self, device: Option<&RenderDevice>) -> u32 {
        if self.static_mesh_batch && self.model_page_budget.is_some() {
            device.map_or(0, StaticMeshInstances::capacity)
        } else {
            0
        }
    }

    pub(crate) fn reserve_forest_model_page(
        &self,
        rows: u32,
    ) -> Option<bevy::render::dedicated_memory::DedicatedGpuReservation> {
        if !self.static_mesh_batch || rows == 0 {
            return None;
        }
        self.model_page_budget
            .as_ref()?
            .reserve(u64::from(rows) * StaticMeshInstances::instance_stride())
    }

    pub(crate) fn reserve_forest_host(&self, bytes: u64) -> Option<crate::memory::Lease> {
        if !self.static_mesh_batch || bytes == 0 {
            return None;
        }
        self.model_host_account
            .as_ref()?
            .reserve_staged(0, bytes, 0)
    }

    pub(crate) fn retain_forest_host(&self, bytes: u64) -> Option<crate::memory::Lease> {
        let mut lease = self.reserve_forest_host(bytes)?;
        lease.confirm_upload(bytes, 0);
        Some(lease)
    }

    pub(crate) fn allows_new_forest_standby(&self) -> bool {
        // Source bindings already own their leases. Pressure gates new
        // standby, while each selector revalidates its current binding first.
        self.static_mesh_batch
            && self
                .model_page_budget
                .as_ref()
                .is_none_or(|budget| budget.pressure() == 0)
    }

    pub(crate) fn forest_material(
        &mut self,
        color: [f32; 3],
        alpha: BaseAlpha,
        recipe: MaterialTextures,
        textures: &crate::texture::TextureStream,
        assets: &mut Assets<StandardMaterial>,
    ) -> Handle<StandardMaterial> {
        let material = self.placement_assets.material(
            color,
            alpha,
            recipe,
            self.static_mesh_batch_deferred,
            assets,
        );
        textures.bind_forest_material(recipe, material.id(), assets);
        if let Handle::Strong(handle) = &material {
            for (role, slot) in recipe.iter() {
                let users = self
                    .placement_assets
                    .forest_materials
                    .entry(slot)
                    .or_default();
                if !users.contains_key(&material.id()) {
                    users.retain(|_, (_, handle)| handle.strong_count() != 0);
                    users.insert(material.id(), (role, Arc::downgrade(handle)));
                }
            }
        }
        material
    }

    pub(crate) fn initialize_record_texture_versions(&mut self, surfaces: &NativeCatalog) {
        self.placement_assets.texture_versions.extend(
            surfaces
                .texture_versions()
                .map(|(slot, version)| (slot, (version, 0))),
        );
    }

    pub(crate) fn configure_forest_deferred_singletons(
        &mut self,
        source: &Arc<PlacementPages>,
        parent: HlodNode,
        bases: GroupPlacementBases,
    ) -> Result<(), String> {
        if !self.static_mesh_batch_deferred {
            return Err("deferred forest singletons require static_mesh_batch_deferred".into());
        }
        self.forest_deferred_singletons = Some(ForestDeferredSingletons {
            space: source.space().id.clone(),
            parent,
            source: Arc::downgrade(source),
            bases: Arc::new(bases),
        });
        Ok(())
    }

    pub(crate) fn configure_forest_leaf_batches(
        &mut self,
        source: &Arc<PlacementPages>,
        bases: GroupPlacementBases,
    ) {
        self.forest_leaf_batches = Some(ForestLeafBatches {
            source: Arc::downgrade(source),
            bases: Arc::new(bases),
        });
    }

    fn forest_leaf_bases(&self, source: &Arc<PlacementPages>) -> Option<Arc<GroupPlacementBases>> {
        let scope = self.forest_leaf_batches.as_ref()?;
        (scope.source.as_ptr() == Arc::as_ptr(source)).then(|| scope.bases.clone())
    }

    pub(crate) fn configure_editor_forest_leaf_batches(
        &mut self,
        space: &str,
        bases: Arc<GroupPlacementBases>,
    ) {
        self.editor_forest_leaf_batches = Some((space.to_owned(), bases));
    }

    fn editor_forest_leaf_bases(&self, space: &str) -> Option<Arc<GroupPlacementBases>> {
        let (configured, bases) = self.editor_forest_leaf_batches.as_ref()?;
        (space == configured).then(|| bases.clone())
    }

    fn forest_singleton_bases(
        &self,
        space: &str,
        page: PlacementPageId,
        source: &Weak<PlacementPages>,
    ) -> Option<Arc<GroupPlacementBases>> {
        if !self.static_mesh_batch_deferred {
            return None;
        }
        if let Some(scope) = &self.forest_leaf_batches
            && scope.source.ptr_eq(source)
        {
            return Some(scope.bases.clone());
        }
        let scope = self.forest_deferred_singletons.as_ref()?;
        (scope.space == space && scope.parent.xz() == page.cell && scope.source.ptr_eq(source))
            .then(|| scope.bases.clone())
    }
}

struct MeshSlotBinding {
    tier: Tier,
    mesh: AssetId<Mesh>,
    forest: Option<ForestDistanceBands>,
    lods: Option<DrawLodSelection>,
    representations: Option<Vec<(Tier, Handle<Mesh>)>>,
}

impl MeshSlotBinding {
    fn selected(geometry: &MeshStream, slot: usize) -> Option<Self> {
        let (tier, mesh) = geometry.selected(slot)?;
        Some(Self {
            tier,
            mesh: mesh.id(),
            forest: geometry.forest_distance_bands(slot),
            lods: None,
            representations: None,
        })
    }

    fn lods(&mut self, geometry: &MeshStream, slot: usize) -> &DrawLodSelection {
        self.lods
            .get_or_insert_with(|| DrawLodSelection::new(geometry, slot))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "one current page scope and its measured visits"
)]
fn bind_draw_geometry(
    name: &str,
    room: &mut PlacementDraws,
    preparation: &mut Preparation,
    geometry: &mut MeshStream,
    slot_bindings: &mut HashMap<usize, Option<MeshSlotBinding>>,
    projected: &PlacementDemand,
    materials: LodMaterialReadiness<'_>,
    commands: &mut Commands,
    trace: &mut Option<DrawLodTrace>,
    trace_reservations: &mut Option<MeshTraceReservations>,
    residual: Option<(&ForestPageResidual, &Arc<()>)>,
    wakeups: Option<&binding::BindingWakeups>,
    mut color_lods: Option<&mut StaticColorLods>,
    separate_main_color: bool,
    work: &mut BindingWork,
    trace_visits: bool,
    visits: &mut ForestProjectionVisits,
) -> io::Result<bool> {
    let candidate_started = work.timings.is_some().then(Instant::now);
    let coverage_changed = match (&room.forest_projection, residual) {
        (Some(old), Some((_, generation))) => old.as_ptr() != Arc::as_ptr(generation),
        (None, None) => false,
        _ => true,
    };
    let shadows = preparation.shadows();
    let main_space = projected.is_main_space(name);
    let separate_main_color =
        separate_main_color && main_space && room.static_draws.deferred && color_lods.is_some();
    let sampled_page = preparation.ready() && main_space && wakeups.is_some();
    let binding_inputs_changed =
        sampled_page && wakeups.is_some_and(|wakeups| wakeups.changed(room));
    let reuse = if sampled_page && !coverage_changed {
        room.motion_binding
            .as_ref()
            .and_then(|sample| sample.reuse(room, projected, shadows, separate_main_color))
            .filter(|_| !binding_inputs_changed)
    } else {
        None
    };
    let selection_started = work.begin_selection(candidate_started);
    if matches!(reuse, Some(binding::PageBindingReuse::Current)) {
        work.finish_selection(selection_started, 0);
        return Ok(false);
    }
    for &(_, tier, savings) in &room.detail_offers {
        geometry.withdraw_main_detail(tier, savings);
    }
    let previous = room.motion_binding.take();
    let had_sample = previous.is_some();
    let heading_only = matches!(reuse, Some(binding::PageBindingReuse::Heading { .. }));
    let retain_hidden_color = matches!(
        reuse,
        Some(binding::PageBindingReuse::Heading {
            retain_hidden_color: true,
            ..
        })
    );
    let mut sampled = if let Some(binding::PageBindingReuse::Heading { outside, .. }) = reuse {
        let mut previous = previous.expect("reusable page binding");
        previous.update_heading(projected, outside, retain_hidden_color);
        room.detail_offers.retain(|(slot, _, _)| {
            previous
                .heading_groups
                .binary_search_by_key(slot, |group| group.slot)
                .is_err()
        });
        Some(previous)
    } else {
        room.detail_offers.clear();
        let mut next = sampled_page
            .then(|| binding::PageBinding::new(room, projected, shadows, separate_main_color))
            .flatten();
        if let (Some(next), Some(mut previous)) = (&mut next, previous) {
            previous.heading_groups.clear();
            next.heading_groups = previous.heading_groups;
        }
        next
    };
    let page_view_changed = sampled.is_some() || had_sample;
    let motion = sampled.as_ref().map_or((0.0, 0.0), |sample| sample.radius);
    let reuse_stock = heading_only
        && separate_main_color
        && projected
            .binding_views()
            .is_some_and(|(_, reflected)| reflected.is_none());
    if coverage_changed {
        room.forest_projection = residual.map(|(_, generation)| Arc::downgrade(generation));
    }
    let residual = residual.map(|(page, _)| page);
    let view = (projected.binding_view_revision, shadows);
    let project = projected.draw_pixels(name, shadows, motion);
    let main_eye = projected.main_eye_position();
    let shared = projected.uses_secondary_geometry(name, shadows);
    let collect_color_bounds = sampled.is_some() && !heading_only;
    let radial_color =
        (sampled.is_some() && !heading_only && residual.is_none() && radial_color_enabled())
            .then(|| projected.main_color_radial_demand())
            .flatten();
    let radial_thresholds = radial_color.is_some() && binding::radial_thresholds_enabled();
    let retained_radial_view = radial_color.as_ref().zip(wakeups).filter(|_| {
        radial_thresholds && separate_main_color && !coverage_changed && !binding_inputs_changed
    });
    let source_revision = room.projection_revision;
    let mut radial_pixel_limits = Vec::new();
    let mut color_bounds: Option<[Vec3; 2]> = None;
    let mut bind_group = |slot,
                          group: &mut MeshGroup|
     -> io::Result<Option<binding::HeadingGroup>> {
        work.groups += 1;
        work.heading_groups += usize::from(heading_only);
        if let Some((radial, wakeups)) = retained_radial_view
            && group.separate_main_color
            && !group.forest_residual_only
            && group.bound.is_some()
            && let Some(sample) = &group.radial_binding
            && sample.slot_is_current(wakeups, slot)
            && sample.reusable(radial, motion.0, source_revision, shadows)
        {
            work.radial_color_groups += 1;
            work.radial_threshold_groups += 1;
            work.radial_threshold_forest_groups += usize::from(sample.forest);
            work.radial_threshold_early_groups += 1;
            work.radial_threshold_reused_groups += 1;
            work.radial_threshold_reused_draws += group.spatial_count;
            if let Some(middle) = group.main_detail
                && group.main_detail_savings > 0
            {
                room.detail_offers
                    .push((slot, middle.tier, group.main_detail_savings));
            }
            return Ok(None);
        }
        let color_ownership_changed = group.separate_main_color != separate_main_color;
        group.separate_main_color = separate_main_color;
        if coverage_changed {
            group.main_view_revision = None;
            if let Some(singletons) = &mut group.forest_singletons {
                singletons.invalidate();
            }
        }
        let Some(binding) = slot_bindings
            .entry(slot)
            .or_insert_with(|| MeshSlotBinding::selected(geometry, slot))
        else {
            group.radial_binding = None;
            return Ok(None);
        };
        let tier = binding.tier;
        let id = binding.mesh;
        let remaining = residual.and_then(|page| page.group(slot));
        let main_spatial = main_space
            && (residual.is_none() || remaining.is_some_and(|group| !group.spatial().is_empty()));
        let residual_only = residual.is_some() && !shared;
        let mut heading_group = None;
        if !group.material_draws.is_empty() {
            group.radial_binding = None;
            if radial_thresholds && group.spatial_count != 0 {
                work.radial_threshold_material_groups += 1;
            }
            // Ready forest material batches select both stock and main color
            // from the same authored distance band. Heading can only affect
            // the placeholder fallback before the first binding is published.
            let radial = separate_main_color
                && group.deferred_material_batches
                && binding.forest.is_some()
                && main_eye.is_some();
            if !radial {
                heading_group = Some(binding::HeadingGroup {
                    slot,
                    color_only: false,
                });
            }
            let choices = &binding
                .lods
                .get_or_insert_with(|| DrawLodSelection::new(geometry, slot))
                .spatial;
            let tiers = binding
                .representations
                .get_or_insert_with(|| geometry.representation_tiers(slot));
            let material_revision = group
                .material_dependencies
                .iter()
                .filter_map(|id| materials.revisions.get(id))
                .copied()
                .max()
                .unwrap_or_default();
            let revision = (
                projected.binding_view_revision,
                material_revision,
                shadows,
                residual_only,
            );
            let tier_change = group
                .material_draw_tiers
                .iter()
                .copied()
                .ne(tiers.iter().map(|(_, mesh)| mesh.id()));
            if group.material_draw_revision != Some(revision)
                || tier_change
                || coverage_changed
                || page_view_changed
                || color_ownership_changed
            {
                let mut priority = 0_u64;
                let update_shared = tier_change
                    || color_ownership_changed
                    || group.material_draw_revision.is_none_or(
                        |(_, material, casts, was_residual)| {
                            (material, casts, was_residual)
                                != (material_revision, shadows, residual_only)
                        },
                    );
                // A prepared HLOD owns main color for covered rows. A camera
                // turn alone updates its residual, leaving ready shared stock
                // pairs available to the shadow and secondary consumers.
                let visit_residual = residual_only || (residual.is_some() && !update_shared);
                let group_draws = (!visit_residual).then_some(group.material_draws.as_slice());
                let mut residual_draws = visit_residual
                    .then_some(remaining)
                    .flatten()
                    .map(|remaining| remaining.spatial().iter().chain(remaining.nonspatial()))
                    .into_iter()
                    .flatten();
                for &draw in group_draws.into_iter().flatten().chain(&mut residual_draws) {
                    let Some(authored) = room.material_lod_draws.get_mut(&draw) else {
                        continue;
                    };
                    let (bounds, widths, count) = authored.footprint(&room.index);
                    let primary = main_space
                        && (visit_residual
                            || residual.is_none_or(|_| {
                                remaining.is_some_and(|remaining| {
                                    remaining.spatial().binary_search(&draw).is_ok()
                                        || remaining.nonspatial().binary_search(&draw).is_ok()
                                })
                            }));
                    if trace_visits && shared {
                        visits.shared_binding_draws += 1;
                        visits.shadow_shared_binding_draws += usize::from(shadows);
                    }
                    if trace_visits && primary {
                        if residual.is_some() {
                            visits.main_residual_binding_draws += 1;
                            visits.main_residual_color_draws += 1;
                        } else {
                            visits.main_original_binding_draws += 1;
                            visits.main_original_color_draws += 1;
                        }
                    }
                    let main_pixels = primary.then(|| {
                        projected.main_footprint(bounds, widths, widths.as_dvec3().length(), motion)
                    });
                    let stock_wanted = |main_pixels| {
                        room.static_draws.lod(draw).map_or(tier.level, |lod| {
                            let (visible, pixels) = project(lod, main_pixels);
                            choices
                                .for_draw(pixels, visible, shadows, room.assets[draw].1)
                                .map_or(tier.level, |(tier, _)| tier.level)
                        })
                    };
                    let separated = separate_main_color
                        && authored.profile.supports_deferred_color()
                        && room.static_draws.lod(draw).is_some();
                    let distance_lod = binding.forest.zip(main_eye).map(|(bands, eye)| {
                        usize::from(bands.level_with_motion(eye, bounds, motion.0))
                    });
                    let wanted = if let Some(level) = distance_lod.filter(|_| {
                        (separated && primary) || main_pixels.is_some_and(|(_, pixels)| pixels > 0)
                    }) {
                        if !separated && shared && main_pixels.is_some_and(|(inside, _)| !inside) {
                            level.min(stock_wanted(main_pixels))
                        } else {
                            level
                        }
                    } else {
                        stock_wanted(main_pixels)
                    };
                    if primary && wanted == 1 {
                        priority = priority.saturating_add(u64::from(count));
                    }
                    authored.startup_wanted = wanted;
                    let current_is_available = room.assets[draw]
                        .1
                        .is_some_and(|id| tiers.iter().any(|(_, mesh)| mesh.id() == id));
                    let selected = authored
                        .select(wanted, tiers, materials.with_textures)
                        .or_else(|| {
                            (!current_is_available
                                && main_pixels.is_none_or(|(inside, pixels)| {
                                    pixels == 0
                                        || (!inside
                                            && projected
                                                .main_footprint(
                                                    bounds,
                                                    widths,
                                                    widths.as_dvec3().length(),
                                                    (0.0, 0.0),
                                                )
                                                .1
                                                == 0)
                                }))
                            .then(|| authored.select(wanted, tiers, materials.prepared))
                            .flatten()
                        });
                    let source = if separated && reuse_stock && current_is_available {
                        None
                    } else if separated {
                        // A secondary view and its caster floor nominate stock geometry.
                        // Main color uses its own ready pair even when its lens turns away.
                        // Forest distance bands also define the stock surface. Keep
                        // that material available to authored directional cohorts.
                        let wanted = distance_lod.unwrap_or_else(|| stock_wanted(Some((false, 0))));
                        authored
                            .select(wanted, tiers, materials.with_textures)
                            .or_else(|| {
                                (!current_is_available)
                                    .then(|| authored.select(wanted, tiers, materials.prepared))
                                    .flatten()
                            })
                    } else {
                        selected
                    };
                    let source_id = source.map(|(_, mesh, _)| mesh.id()).or(room.assets[draw].1);
                    let source_material =
                        source.map_or(room.assets[draw].2, |(_, _, material)| material.id());
                    if let Some(color_lods) = color_lods.as_deref_mut()
                        && let Some(lod) = room.static_draws.lod_mut(draw)
                        && (separated || color_ownership_changed)
                    {
                        let candidate = if separated && primary {
                            source_id
                                .zip(selected)
                                .and_then(|(source, (_, mesh, material))| {
                                    (source != mesh.id() || source_material != material.id())
                                        .then_some(StaticColorLod {
                                            source,
                                            mesh: mesh.id(),
                                            material: material.id(),
                                        })
                                })
                        } else {
                            None
                        };
                        work.color_selections += usize::from(lod.select_color(
                            room.assets[draw].0,
                            candidate,
                            color_lods,
                        ));
                    }
                    let Some((tier, mesh, material)) = source else {
                        continue;
                    };
                    let unbound = room.assets[draw].1.is_none();
                    let changed =
                        lod_materials::install(&mut room.assets[draw], mesh, material, commands);
                    authored.active_level = Some(tier.level);
                    if !changed {
                        continue;
                    }
                    work.material_draws += 1;
                    work.component_commands += 1;
                    room.ray_watch.invalidate();
                    room.mesh_binding_revision += 1;
                    if unbound {
                        *preparation = Preparation::Unassigned;
                    }
                    if let Some(trace) = &mut *trace {
                        trace.bind(
                            geometry,
                            name,
                            room.root,
                            draw,
                            slot,
                            tier.level,
                            mesh.id(),
                            count as usize,
                        )?;
                    }
                }
                group.material_draw_revision = Some(revision);
                group.material_draw_tiers.clear();
                group
                    .material_draw_tiers
                    .extend(tiers.iter().map(|(_, mesh)| mesh.id()));
                group.material_draw_priority = priority;
            }
            if let Some(middle) = geometry.main_detail_lod(slot)
                && group.material_draw_priority > 0
            {
                room.detail_offers
                    .push((slot, middle.tier, group.material_draw_priority));
            }
            if group.material_draws.len() == group.draws.len() {
                return Ok(heading_group);
            }
        }
        let shared_scope_changed = group.forest_residual_only != residual_only;
        group.forest_residual_only = residual_only;
        if let Some(bands) = binding.forest {
            if group.bound.is_none() && group.forest_singletons.is_none() {
                group.forest_singletons =
                    ForestSingletonLods::new(group.members.iter().filter_map(|&index| {
                        let member = &room.mesh_placements[index];
                        if room.material_lod_draws.contains_key(&member.draw) {
                            return None;
                        }
                        let is_batch = member
                            .draw
                            .checked_sub(room.static_draws.start)
                            .is_some_and(|index| index < room.static_draws.counts.len());
                        if is_batch
                            || room.index.draw_range(member.ordinal).len() != 1
                            || !geometry.allows_forest_singleton(&member.record)
                        {
                            return None;
                        }
                        commands
                            .entity(room.assets[member.draw].0)
                            .insert(bevy::pbr::MainViewSingletonLod);
                        Some((member.draw, member.subject))
                    }));
            }
            if let Some(singletons) = &mut group.forest_singletons {
                group.radial_binding = None;
                work.radial_threshold_singleton_groups += usize::from(radial_thresholds);
                let (visited, offer) = singletons.bind(
                    binding.lods(geometry, slot),
                    tier,
                    id,
                    bands,
                    main_space,
                    residual.map(|_| remaining.map_or(&[][..], |group| group.nonspatial())),
                    &room.assets,
                    &room.index,
                    geometry,
                    projected,
                    commands,
                    motion.0,
                );
                room.detail_offers.extend(
                    offer
                        .filter(|&(_, savings)| savings > 0)
                        .map(|(tier, savings)| (slot, tier, savings)),
                );
                if trace_visits {
                    if residual.is_some() {
                        visits.main_residual_color_draws += visited;
                    } else {
                        visits.main_original_color_draws += visited;
                    }
                }
            }
        }
        if group.spatial_count > 0 {
            let forest_bands = binding.forest;
            let selection = binding.lods(geometry, slot);
            let choices = &selection.spatial;
            let available = choices.handles();
            let retained = choices.retained_handle();
            let detail = available[1].is_some() || retained.is_some();
            let view_changed = detail
                && (group.view_revision != Some(view) || shared_scope_changed || page_view_changed);
            let main_detail = main_spatial.then_some(selection.main_detail).flatten();
            let main_visual = main_spatial.then_some(selection.main_visual).flatten();
            let color_only = separate_main_color
                && !residual_only
                && group.material_draws.is_empty()
                && group.forest_singletons.is_none()
                && (main_visual.is_some() || main_detail.is_none());
            if group.spatial_count > group.spatial_material_draws
                && (detail || main_visual.is_some())
            {
                // An entirely hidden main color batch keeps its current
                // selection, and the shared stock choice uses the radial
                // caster floor. The standalone middle-LOD heuristic still
                // uses that floor, and mixed slots may have other offers.
                heading_group = Some(binding::HeadingGroup { slot, color_only });
            }
            let forest = main_visual.and(forest_bands);
            let radial_color = radial_color
                .as_ref()
                .filter(|_| color_only && heading_group.is_some());
            if radial_color.is_some() {
                heading_group = None;
                work.radial_color_groups += 1;
            }
            let main_view_changed = main_visual.is_some()
                && (group.main_view_revision != Some(projected.main_revision) || page_view_changed);
            let threshold_view = radial_color
                .filter(|_| radial_thresholds)
                .and_then(|radial| Some((radial, radial.threshold_window()?)));
            work.radial_threshold_groups += usize::from(threshold_view.is_some());
            work.radial_threshold_forest_groups +=
                usize::from(threshold_view.is_some() && forest.is_some());
            if threshold_view.is_none() {
                group.radial_binding = None;
            }
            let retained_radial = threshold_view.is_some_and(|(radial, _)| {
                !binding_inputs_changed
                    && !coverage_changed
                    && !shared_scope_changed
                    && !color_ownership_changed
                    && group.bound == Some(id)
                    && group.available_meshes == available
                    && group.retained_mesh == retained
                    && group.main_detail == main_detail
                    && group.main_visual == main_visual
                    && group.radial_binding.as_ref().is_some_and(|sample| {
                        !sample.slot_revision_changed(wakeups, slot)
                            && sample.reusable(radial, motion.0, source_revision, shadows)
                    })
            });
            if retained_radial {
                work.radial_threshold_reused_groups += 1;
                work.radial_threshold_reused_draws += group.spatial_count;
            } else if radial_color.is_some()
                || view_changed
                || available != group.available_meshes
                || retained != group.retained_mesh
                || main_detail != group.main_detail
                || main_view_changed
                || main_visual != group.main_visual
                || shared_scope_changed
                || coverage_changed
                || color_ownership_changed
            {
                #[cfg(feature = "tracy")]
                let _zone = work
                    .trace_spatial_groups
                    .then(|| info_span!("streaming.geometry.spatial_draw_lod").entered());
                let mut savings = 0u64;
                let originals = &group.draws[..group.spatial_count];
                let remaining = remaining.map_or(&[][..], |group| group.spatial());
                let draws = if residual_only { remaining } else { originals };
                // The published roster already identifies entirely ordinary groups.
                let check_material_draws = group.spatial_material_draws != 0;
                let mut radial_binding = threshold_view.map(|(radial, window)| {
                    geometry.radial_lod_pixel_limits(
                        slot,
                        choices,
                        shadows,
                        window,
                        &mut radial_pixel_limits,
                    );
                    work.radial_threshold_scanned_draws += draws.len();
                    let mut sample =
                        binding::RadialBinding::new(*radial, motion.0, source_revision, shadows);
                    sample.set_slot_revision(
                        wakeups.and_then(|wakeups| {
                            wakeups.radial_slot_revision(slot, tier, id, *selection)
                        }),
                        forest.is_some(),
                    );
                    sample
                });
                let forest_distances = forest.map(ForestDistanceBands::distances);
                if work.timings.is_some() {
                    work.spatial_lod_groups += 1;
                    work.spatial_candidates += draws.len();
                    if check_material_draws {
                        work.spatial_material_checks += draws.len();
                    }
                }
                let mut main_draws = remaining.iter().peekable();
                for &draw in draws {
                    // Compare two existing ordered slices while visiting shared
                    // bindings. The primary consumer never searches a covered roster.
                    let primary =
                        residual.is_none() || main_draws.next_if(|&&next| next == draw).is_some();
                    if check_material_draws && room.material_lod_draws.contains_key(&draw) {
                        continue;
                    }
                    if trace_visits && shared {
                        visits.shared_binding_draws += 1;
                        visits.shadow_shared_binding_draws += usize::from(shadows);
                    }
                    let (lod, poses) = room
                        .static_draws
                        .lod_and_poses_mut(draw)
                        .expect("published spatial batch");
                    if collect_color_bounds && color_only && radial_color.is_none() {
                        color_bounds = Some(color_bounds.map_or(lod.bounds, |[min, max]| {
                            [min.min(lod.bounds[0]), max.max(lod.bounds[1])]
                        }));
                    }
                    if primary && main_space && trace_visits {
                        if residual.is_some() {
                            visits.main_residual_binding_draws += 1;
                        } else {
                            visits.main_original_binding_draws += 1;
                        }
                    }
                    if primary
                        && (radial_color.is_some()
                            || main_view_changed
                            || (separate_main_color && view_changed)
                            || color_ownership_changed)
                    {
                        (lod.main_in_crop, lod.main_pixels) = radial_color.map_or_else(
                            || {
                                projected.main_footprint(
                                    lod.bounds,
                                    lod.widths,
                                    lod.diameter,
                                    motion,
                                )
                            },
                            |radial| {
                                let pixels = if let Some(sample) = &mut radial_binding {
                                    let distance = radial.distance(lod.bounds);
                                    sample.observe(
                                        distance,
                                        lod.diameter,
                                        &radial_pixel_limits,
                                        forest_distances,
                                    );
                                    radial.pixels_at_distance(distance, lod.diameter, motion.0)
                                } else {
                                    radial.pixels(lod.bounds, lod.diameter, motion.0)
                                };
                                (true, pixels)
                            },
                        );
                        lod.main_forest_lod = forest.zip(main_eye).map_or(0, |(bands, eye)| {
                            bands.level_with_motion(eye, lod.bounds, motion.0)
                        });
                    }
                    if radial_color.is_some() {
                        lod.color_visible = true;
                        lod.pixels = lod.main_pixels;
                    } else if view_changed
                        || (coverage_changed && primary && detail)
                        || color_ownership_changed
                    {
                        let primary_footprint = (primary
                            && (main_visual.is_some() || (separate_main_color && view_changed)))
                            .then_some((lod.main_in_crop, lod.main_pixels));
                        (lod.color_visible, lod.pixels) = project(lod, primary_footprint);
                    }
                    let (entity, current, material) = &mut room.assets[draw];
                    if primary && main_space && trace_visits {
                        if residual.is_some() {
                            visits.main_residual_color_draws += 1;
                        } else {
                            visits.main_original_color_draws += 1;
                        }
                    }
                    let current_stock = current.filter(|_| reuse_stock);
                    // An invisible draw keeps its color choice. The middle
                    // heuristic can still offer detail from the caster floor
                    // when it has no independent view selection.
                    if current_stock.is_some()
                        && (!primary || lod.main_pixels == 0)
                        && (main_visual.is_some() || main_detail.is_none())
                    {
                        continue;
                    }
                    let (visual_stock, visual_stock_id) = choices
                        .for_draw(lod.pixels, lod.color_visible, shadows, *current)
                        .expect("confirmed group");
                    let stock = if current_stock.is_some() {
                        None
                    } else if separate_main_color {
                        let (visible, pixels) = if radial_color.is_some() {
                            (false, if shadows { lod.main_pixels } else { 0 })
                        } else {
                            project(lod, Some((false, 0)))
                        };
                        choices.for_draw(pixels, visible, shadows, *current)
                    } else {
                        Some((visual_stock, visual_stock_id))
                    };
                    let chosen_id = current_stock
                        .or_else(|| stock.map(|(_, mesh)| mesh))
                        .expect("confirmed stock representation");
                    let target = if !primary {
                        None
                    } else if let Some(visual) = main_visual {
                        let (target, benefit) = if main_eye.is_none() || lod.main_pixels == 0 {
                            let target = lod.main_detail.filter(|&old| {
                                *current == Some(chosen_id)
                                    && visual.contains(choices, main_detail, old)
                            });
                            (target, 0)
                        } else if forest.is_some() {
                            geometry.main_forest_choice(
                                visual,
                                choices,
                                main_detail,
                                visual_stock,
                                lod.main_forest_lod,
                                lod.members.len(),
                            )
                        } else {
                            geometry.main_visual_choice(
                                visual,
                                choices,
                                main_detail,
                                visual_stock,
                                lod.main_pixels,
                                lod.members.len(),
                            )
                        };
                        savings = savings.saturating_add(benefit);
                        target
                    } else {
                        main_detail.and_then(|middle| {
                            let benefit = geometry.main_detail_savings(
                                middle,
                                choices,
                                visual_stock,
                                lod.pixels,
                                lod.members.len(),
                            );
                            savings = savings.saturating_add(benefit);
                            middle.ready.filter(|_| benefit > 0)
                        })
                    };
                    if let Some(color_lods) = color_lods.as_deref_mut()
                        && (separate_main_color || color_ownership_changed)
                    {
                        let mesh = if !primary || !separate_main_color {
                            None
                        } else if lod.main_pixels == 0 {
                            // Retain the last valid selection while the view
                            // has no footprint. Re-entry always uses live LOD.
                            lod.held_color_mesh(chosen_id).filter(|&mesh| {
                                available.contains(&Some(mesh))
                                    || retained == Some(mesh)
                                    || main_detail.is_some_and(|detail| detail.ready == Some(mesh))
                                    || main_visual.is_some_and(|visual| {
                                        visual.contains(choices, main_detail, mesh)
                                    })
                            })
                        } else {
                            target.or(Some(visual_stock_id))
                        };
                        let color =
                            mesh.filter(|&mesh| mesh != chosen_id)
                                .map(|mesh| StaticColorLod {
                                    source: chosen_id,
                                    mesh,
                                    material: *material,
                                });
                        work.color_selections +=
                            usize::from(lod.select_color(*entity, color, color_lods));
                    }
                    if separate_main_color {
                        if lod.main_detail.is_some() {
                            commands
                                .entity(*entity)
                                .remove::<bevy::pbr::MainViewMeshLod>();
                            work.component_commands += 1;
                            lod.main_detail = None;
                        }
                    } else if primary {
                        if let Some(target) = target {
                            if lod.main_detail != Some(target) || *current != Some(chosen_id) {
                                commands
                                    .entity(*entity)
                                    .insert(bevy::pbr::MainViewMeshLod::new(
                                        chosen_id,
                                        target,
                                        *material,
                                        poses.clone(),
                                    ));
                                work.component_commands += 1;
                            }
                        } else if lod.main_detail.is_some() {
                            commands
                                .entity(*entity)
                                .remove::<bevy::pbr::MainViewMeshLod>();
                            work.component_commands += 1;
                        }
                        lod.main_detail = target;
                    }
                    if *current == Some(chosen_id) {
                        continue;
                    }
                    let (chosen, _) = stock.expect("new stock representation");
                    *current = Some(chosen_id);
                    work.spatial_draws += 1;
                    work.component_commands += 1;
                    room.ray_watch.invalidate();
                    room.mesh_binding_revision += 1;
                    commands
                        .entity(*entity)
                        .insert(Mesh3d(geometry.confirmed_handle(chosen).clone()));
                    if let Some(trace) = &mut *trace {
                        trace.bind(
                            geometry,
                            name,
                            room.root,
                            draw,
                            slot,
                            chosen.level,
                            chosen_id,
                            lod.members.len(),
                        )?;
                    }
                    geometry.attachments(
                        chosen,
                        name,
                        trace_reservations,
                        lod.members.iter().map(|&member| {
                            (room.mesh_placements[member].record.as_ref(), *material)
                        }),
                    );
                }
                group.view_revision = detail.then_some(view);
                group.available_meshes = available;
                group.retained_mesh = retained;
                group.main_detail = main_detail;
                group.main_detail_savings = savings;
                group.main_visual = main_visual;
                group.main_view_revision = main_visual.map(|_| projected.main_revision);
                group.radial_binding = radial_binding;
            }
            if let Some(middle) = main_detail
                && group.main_detail_savings > 0
            {
                room.detail_offers
                    .push((slot, middle.tier, group.main_detail_savings));
            }
        }
        if group.bound == Some(id) && !shared_scope_changed {
            return Ok(heading_group);
        }
        if let Some(installed) = group.installed_skins
            && group.bound.is_none()
        {
            if installed != group.members.len() {
                return Ok(heading_group);
            }
        } else {
            let draws = if residual_only {
                remaining.map_or(&[][..], |remaining| remaining.nonspatial())
            } else {
                &group.draws[group.spatial_count..]
            };
            let mesh = geometry.confirmed_handle(tier);
            for &draw in draws {
                if room.material_lod_draws.contains_key(&draw) {
                    continue;
                }
                if trace_visits && shared {
                    visits.shared_binding_draws += 1;
                    visits.shadow_shared_binding_draws += usize::from(shadows);
                }
                if trace_visits && main_space && residual.is_none() {
                    visits.main_original_binding_draws += 1;
                } else if trace_visits && main_space && residual_only {
                    visits.main_residual_binding_draws += 1;
                }
                let (entity, current, _) = &mut room.assets[draw];
                if *current == Some(id) {
                    continue;
                }
                room.ray_watch.invalidate();
                room.mesh_binding_revision += 1;
                *current = Some(id);
                work.shared_draws += 1;
                work.component_commands += 1;
                commands.entity(*entity).insert(Mesh3d(mesh.clone()));
            }
        }
        if group.bound.is_none() {
            room.ray_watch.invalidate();
            *preparation = Preparation::Unassigned;
        }
        group.bound = Some(id);
        if group.members.is_empty() {
            return Ok(heading_group);
        }
        geometry.attachments(
            tier,
            name,
            trace_reservations,
            group.members.iter().map(|&member| {
                let p = &room.mesh_placements[member];
                (p.record.as_ref(), room.assets[p.draw].2)
            }),
        );
        Ok(heading_group)
    };
    if heading_only {
        let mut hidden = 0;
        for group in &sampled.as_ref().expect("heading binding").heading_groups {
            if retain_hidden_color && group.color_only {
                hidden += 1;
                continue;
            }
            let slot = group.slot;
            bind_group(
                slot,
                room.mesh_groups.get_mut(&slot).expect("current page group"),
            )?;
        }
        work.hidden_color_groups += hidden;
    } else {
        for (&slot, group) in &mut room.mesh_groups {
            if let Some(group) = bind_group(slot, group)?
                && let Some(sample) = &mut sampled
            {
                sample.heading_groups.push(group);
            }
        }
        if let Some(sample) = &mut sampled {
            sample.set_color_bounds(color_bounds, room, projected);
        }
    }
    room.motion_binding = sampled;
    for &(_, tier, savings) in &room.detail_offers {
        geometry.request_main_detail(tier, savings);
    }
    work.finish_selection(selection_started, room.detail_offers.len());
    Ok(true)
}

fn radial_color_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MUNDUS_STATIC_COLOR_LOD").as_deref() != Ok("projected"))
}

pub(crate) fn pipeline_ready(cache: &PipelineCache, id: CachedRenderPipelineId) -> Result<bool, String> {
    pipeline_state_ready(cache.get_render_pipeline_state(id))
        .map_err(|err| format!("pipeline {id:?}: {err}"))
}

fn pipeline_state_ready(state: &CachedPipelineState) -> Result<bool, String> {
    match state {
        CachedPipelineState::Ok(_) => Ok(true),
        CachedPipelineState::Err(
            ShaderCacheError::ShaderNotLoaded(_) | ShaderCacheError::ShaderImportNotYetAvailable,
        )
        | CachedPipelineState::Queued
        | CachedPipelineState::Creating(_) => Ok(false),
        CachedPipelineState::Err(err) => Err(err.to_string()),
    }
}

#[derive(SystemParam)]
pub struct SunReadiness<'w, 's> {
    lights: Query<
        'w,
        's,
        (
            &'static MainEntity,
            &'static ExtractedDirectionalLight,
            Option<&'static RenderShadowMapVisibleEntities>,
        ),
    >,
    phases: Res<'w, ViewBinnedRenderPhases<Shadow>>,
    pending: Res<'w, PendingShadowQueues>,
    specialized: Res<'w, SpecializedShadowMaterialPipelineCache>,
    warmups: Res<'w, DirectionalShadowPipelineWarmups>,
    mesh_instances: Res<'w, RenderMeshInstances>,
    material_instances: Res<'w, RenderMaterialInstances>,
    materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
}

type ShadowCascade<'a> = (&'a BinnedRenderPhase<Shadow>, &'a ViewPendingQueues);

struct SunCascade<'a> {
    retained: RetainedViewEntity,
    queue: ShadowCascade<'a>,
    visible: Option<&'a RenderVisibleEntitiesClass>,
}

impl SunReadiness<'_, '_> {
    fn cascades(
        &self,
        sun: Entity,
        view: RoomView,
    ) -> Option<impl Iterator<Item = Option<SunCascade<'_>>> + '_> {
        let (_, light, visible) = self.lights.iter().find(|(id, ..)| id.id() == sun)?;
        if light.shadow_maps_enabled != view.shadows {
            return None;
        }
        let count = if view.shadows {
            light.cascade_shadow_config.bounds.len()
        } else {
            0
        };
        Some((0..count).map(move |index| {
            let retained =
                RetainedViewEntity::new(sun.into(), Some(view.camera.into()), index as u32);
            Some(SunCascade {
                retained,
                queue: self
                    .phases
                    .get(&retained)
                    .zip(self.pending.get(&retained))?,
                visible: visible
                    .and_then(|views| views.subviews.get(&retained))
                    .and_then(|(_, view)| view.get::<Mesh3d>()),
            })
        }))
    }

    fn ready_batches(
        &self,
        sun: Entity,
        view: RoomView,
        pipelines: &PipelineCache,
    ) -> Result<Option<usize>, String> {
        let Some(cascades) = self.cascades(sun, view) else {
            return Ok(None);
        };
        let mut batch_count = 0;
        for cascade in cascades {
            let Some(SunCascade {
                queue: (phase, queue),
                ..
            }) = cascade
            else {
                return Ok(None);
            };
            if !queue.current_frame.is_empty() {
                return Ok(None);
            }
            // A legitimately empty cascade is ready. Check pipelines only for
            // actual queued shadow draws, including the portal camera's cascades.
            let batches = phase
                .multidrawable_meshes
                .keys()
                .chain(phase.batchable_meshes.keys().map(|(batch, _)| batch))
                .chain(phase.unbatchable_meshes.keys().map(|(batch, _)| batch));
            for batch in batches {
                batch_count += 1;
                if !pipeline_ready(pipelines, batch.pipeline)? {
                    return Ok(None);
                }
            }
        }
        Ok(Some(batch_count))
    }

    fn page_ready(
        &self,
        sun: Entity,
        view: RoomView,
        world: &World,
        draws: &PlacementDraws,
        pipelines: &PipelineCache,
    ) -> Result<bool, String> {
        let Some(cascades) = self.cascades(sun, view) else {
            return Ok(false);
        };
        for cascade in cascades {
            let Some(cascade) = cascade else {
                return Ok(false);
            };
            let draws = draws.draws().map(|(entity, _, _)| {
                (
                    entity.into(),
                    world.get::<RenderEntity>(entity).map(|render| render.id()),
                )
            });
            if !page_shadow_cascade_ready(
                cascade.queue,
                draws,
                |id| pipeline_ready(pipelines, id),
                |main, render| {
                    self.shadow_ready_without_bin(&cascade, main, render, world, pipelines)
                },
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn shadow_ready_without_bin(
        &self,
        cascade: &SunCascade<'_>,
        main: MainEntity,
        render: Option<Entity>,
        world: &World,
        pipelines: &PipelineCache,
    ) -> Result<bool, String> {
        let entity = main.id();
        let warm = world
            .get::<DirectionalShadowWarmup>(entity)
            .is_some_and(|warmup| {
                cascade.retained.main_entity.id() == warmup.0.light
                    && cascade
                        .retained
                        .auxiliary_entity
                        .is_some_and(|eye| eye.id() == warmup.0.camera)
            });
        let visible = cascade.visible.is_some_and(|visible| {
            visible.entity_pair_is_visible(render.unwrap_or(Entity::PLACEHOLDER), main)
                || visible.entity_pair_is_visible(Entity::PLACEHOLDER, main)
        });
        if !warm && !visible {
            return Ok(true);
        }
        if world.get::<NotShadowCaster>(entity).is_some() {
            return Ok(true);
        }
        let Some((mesh, material)) = world
            .get::<Mesh3d>(entity)
            .zip(world.get::<MeshMaterial3d<StandardMaterial>>(entity))
        else {
            return Ok(false);
        };
        let material_id = material.id().untyped();
        let Some(material) = self.materials.get(material_id) else {
            return Ok(false);
        };
        if !material.properties.shadows_enabled {
            return Ok(true);
        }
        let extracted_matches = self.mesh_instances.mesh_asset_id(main) == Some(mesh.id())
            && self
                .material_instances
                .instances
                .get(&main)
                .is_some_and(|instance| instance.asset_id == material_id);
        if extracted_matches
            && let Some(&(pipeline, _, _)) = self
                .specialized
                .get(&cascade.retained)
                .and_then(|view| view.get(&main))
            && pipeline_ready(pipelines, pipeline)?
        {
            // A later visibility change can leave a current stock pipeline
            // without a bin. It still warms this exact caster variant.
            return Ok(true);
        }
        if visible {
            return Ok(false);
        }
        // A genuinely hidden caster has only the shader warmup receipt.
        match self.warmups.pipeline(
            cascade.retained,
            main,
            mesh.id(),
            material_id,
            world.get::<Lightmap>(entity).is_some(),
        ) {
            Some(pipeline) => pipeline_ready(pipelines, pipeline),
            None => Ok(false),
        }
    }
}

fn page_shadow_cascade_ready(
    (phase, queue): ShadowCascade<'_>,
    draws: impl Iterator<Item = (MainEntity, Option<Entity>)>,
    pipeline_ready: impl Fn(CachedRenderPipelineId) -> Result<bool, String>,
    ready_without_bin: impl Fn(MainEntity, Option<Entity>) -> Result<bool, String>,
) -> Result<bool, String> {
    for (main, render) in draws {
        // GPU culling uses main-world identities with a placeholder render entity.
        if queue.current_frame.contains(&(Entity::PLACEHOLDER, main))
            || render.is_some_and(|render| queue.current_frame.contains(&(render, main)))
        {
            return Ok(false);
        }
        let ready = match phase.queued_batch(main) {
            Some(batch) => pipeline_ready(batch.pipeline)?,
            None => ready_without_bin(main, render)?,
        };
        if !ready {
            return Ok(false);
        }
    }
    Ok(true)
}

/// DrawMesh skips even direct draws until GPU mesh preprocessing and the
/// current eye's bind groups are ready. CPU preprocessing has no such gate.
fn drawable_eyes(
    cameras: [Entity; 2],
    gpu_pipelines_loaded: Option<bool>,
    has_bind_groups: impl Fn(Entity) -> bool,
) -> [Option<Entity>; 2] {
    cameras.map(|eye| {
        gpu_pipelines_loaded
            .is_none_or(|loaded| loaded && has_bind_groups(eye))
            .then_some(eye)
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Readiness inspects the actual mesh, material, skin, instance and light render resources"
)]
pub fn gpu_readiness(
    mut main_world: ResMut<MainWorld>,
    mut ray_proofs: Option<ResMut<ray_draws::Proofs>>,
    skins: Res<bevy::pbr::SkinUniforms>,
    meshes: Res<RenderAssets<RenderMesh>>,
    mesh_instances: Res<bevy::pbr::RenderMeshInstances>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    pipelines: Res<PipelineCache>,
    specialized: Res<SpecializedMaterialPipelineCache>,
    sunlight: SunReadiness,
    preprocessing: Option<Res<PreprocessPipelines>>,
    support: Res<GpuPreprocessingSupport>,
    bound_views: Query<(), With<PreprocessBindGroups>>,
    deferred: deferred::DeferredReadiness,
    buffers: Option<Res<StaticMeshInstanceBuffers>>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.ack.room").entered();
    if !main_world.resource::<Stream>().retiring_skins.is_empty() {
        main_world
            .resource_mut::<Stream>()
            .acknowledge_skin_release(|e| skins.skin_index(e.into()).is_some());
    }
    let shared = &main_world.resource::<Stream>().placement_assets;
    if !shared.lod_materials.is_empty()
        && (shared.lod_material_watch_changed || materials.is_changed())
    {
        let shared = &mut main_world
            .resource_mut::<Stream>()
            .into_inner()
            .placement_assets;
        shared.observe_lod_materials(|id| materials.get(id.untyped()).is_some());
    }
    let stream = main_world.resource::<Stream>();
    let trace_placement_draws = stream.ray_environment.is_some();
    let phase = main_world
        .get_resource::<StreamingPhase>()
        .copied()
        .unwrap_or_default();
    let mut ray_budget = crate::frame_budget::FrameBudget::new(
        phase.allowance(stream.ray_draw_allowance),
        Instant::now,
    );
    if let Some(proofs) = ray_proofs.as_deref_mut() {
        proofs.prune(&mut main_world, &mut ray_budget);
    }
    let readiness_probe = bevy::log::tracing::enabled!(target: "mundus_viewer::placement_readiness", bevy::log::Level::DEBUG)
        .then(|| main_world.get_resource::<bevy::diagnostic::FrameCount>())
        .flatten()
        .map(|frame| frame.0)
        .filter(|frame| *frame >= 240 && frame.is_multiple_of(120));
    let stream = main_world.resource::<Stream>();
    if stream.aperture_ready
        && stream.resident.values().all(|room| {
            room.preparation.ready()
                && room.pages.as_ref().is_none_or(|pages| {
                    pages.resident.values().all(|page| {
                        page.sections().all(|(_, preparation)| preparation.ready())
                            && (!trace_placement_draws || !page.draws.ray_watch.pending())
                    })
                })
        })
    {
        return;
    }
    let Some(surface) = main_world.get_resource::<Surface>() else {
        return;
    };
    let (main, aperture) = (surface.main_camera, surface.entity);
    let drawable = drawable_eyes(
        [main, surface.portal_camera],
        preprocessing
            .as_ref()
            .map(|p| p.pipelines_are_loaded(&pipelines, &support)),
        |eye| {
            main_world
                .get::<RenderEntity>(eye)
                .is_some_and(|r| bound_views.contains(r.id()))
        },
    );
    let mixed = stream.static_mesh_batch_deferred;
    let draw_ready = |camera: Entity, mesh: Entity| -> Result<bool, String> {
        if !drawable.contains(&Some(camera)) {
            return Ok(false);
        }
        let view = RetainedViewEntity::new(camera.into(), None, 0);
        let Some(id) = specialized
            .get(&view)
            .and_then(|draws| draws.get(&bevy::render::sync_world::MainEntity::from(mesh)))
        else {
            return Ok(false);
        };
        pipeline_ready(&pipelines, *id)
            .map_err(|err| format!("view {camera:?}, mesh {mesh:?}: {err}"))
    };
    let render_ready = |view: RoomView,
                        (entity, mesh, material): RenderDrawAsset,
                        covered_color: bool|
     -> Result<bool, String> {
        let Some((mesh, material)) = mesh
            .filter(|id| meshes.get(*id).is_some())
            .zip(materials.get(material))
        else {
            return Ok(false);
        };
        if mixed && material.properties.render_method == OpaqueRendererMethod::Deferred {
            Ok(drawable.contains(&Some(view.camera))
                && (covered_color
                    || deferred.draw_ready(view.camera, entity, mesh, material, &pipelines)?))
        } else {
            draw_ready(view.camera, entity)
        }
    };
    let placement_ready = |view: RoomView,
                           draws: &PlacementDraws,
                           allow_covered_color: bool|
     -> Result<bool, String> {
        if draws
            .mesh_groups
            .values()
            .any(|g| g.installed_skins.is_some_and(|built| built < g.draws.len()))
        {
            return Ok(false);
        }
        let mut ready = true;
        let retained = RetainedViewEntity::new(view.camera.into(), None, 0);
        for draw in draws.draws() {
            // An authoritative cut can keep this draw out of the main deferred
            // bin indefinitely. The draw's backing and independent consumers
            // still use their ordinary readiness checks.
            let covered_color = allow_covered_color
                && buffers.as_ref().is_some_and(|buffers| {
                    buffers.authoritative_source_covered(retained, draw.0.into())
                });
            ready &= render_ready(view, draw, covered_color)?;
        }
        for (i, &count) in draws.static_draws.counts.iter().enumerate() {
            let (entity, mesh, _) = draws.assets[draws.static_draws.start + i];
            if mesh.and_then(|mesh| buffers.as_ref()?.instance_count(entity.into(), mesh))
                != Some(count)
            {
                return Ok(false);
            }
        }
        Ok(ready
            && draws
                .mesh_groups
                .values()
                .filter(|g| g.installed_skins.is_some())
                .flat_map(|g| &g.draws)
                .all(|&i| skins.skin_index(draws.assets[i].0.into()).is_some()))
    };
    // During extraction the mesh-instance table and view pipelines describe the
    // preceding render. Preparation::check waits out the replacement extraction.
    let extracted_mesh = |entity: Entity| mesh_instances.mesh_asset_id(entity.into());
    let shadow_ready = |sun, view: RoomView| -> Result<Option<usize>, String> {
        match sun {
            Some(sun) => sunlight.ready_batches(sun, view, &pipelines),
            None => Ok(Some(0)),
        }
    };
    let result =
        main_world.resource_scope(|world, mut stream: Mut<Stream>| -> Result<(), String> {
            let copy_ready = !mixed || deferred.copy_ready(&pipelines)?;
            let view_ready = |view: RoomView| -> Result<bool, String> {
                Ok(copy_ready && (!mixed || deferred.view_ready(view.camera, &pipelines)?))
            };
            if !stream.aperture_ready {
                stream.aperture_ready = draw_ready(main, aperture)?;
            }
            let Stream {
                resident,
                binding_pages,
                placement_demand_changes,
                ..
            } = &mut *stream;
            for (name, room) in resident {
                let published_main = room.prepared_view().filter(|view| view.camera == main);
                let mut shadow_preparation = None;
                let mut shadows_for = |view: RoomView| {
                    if let Some((previous, batches)) = shadow_preparation
                        && previous == view
                    {
                        return Ok(batches);
                    }
                    let batches = if view_ready(view)? {
                        shadow_ready(room.sun, view)?
                    } else {
                        None
                    };
                    shadow_preparation = Some((view, batches));
                    Ok::<_, String>(batches)
                };
                let current_view = room.preparation.check();
                if let Some(view) = current_view
                    && view.camera == main
                    && room.terrain.is_some()
                    && matches!(room.terrain_display, TerrainDisplay::Waiting | TerrainDisplay::Preview)
                    && world.resource::<crate::terrain::TerrainStream>()
                        .initial_near_visible(name, room.root)
                    && !room.terrain_draws.is_empty()
                    && room.terrain_draws.values().copied()
                        .try_fold(true, |ok, draw| Ok::<_, String>(ok & render_ready(view, draw, false)?))?
                {
                    room.terrain_display = TerrainDisplay::Prepared;
                }
                if let Some(view) = current_view
                    && room.covered()
                    && (view.camera != main || room.terrain.is_none()
                        || room.terrain_display == TerrainDisplay::Visible)
                    && let Some(shadow_batches) = shadows_for(view)?
                    && placement_ready(view, &room.placements, false)?
                    && room.terrain_draws.values().copied().chain(room.water_draws.iter().copied())
                        .try_fold(true, |ok, draw| Ok::<_, String>(ok & render_ready(view, draw, false)?))?
                {
                    if room.placements.pose_bytes != 0 {
                        info!("skin_gpu_ready space={name} pose_reserved_bytes={} staging_bytes={} current_buffer_bytes={} previous_buffer_bytes={}",
                            room.placements.pose_bytes, skins.current_staging_buffer.len()*size_of::<Mat4>(), skins.current_buffer.size(), skins.prev_buffer.size());
                    }
                    room.placements.log_batches("gpu_ready", name);
                    room.preparation = Preparation::Ready(view);
                    for (entity, _, _) in room.draws() {
                        world.entity_mut(entity).remove::<NoFrustumCulling>();
                    }
                    if room.pages.is_none() {
                        info!(
                            "GPU ready {name} view={} shadows_enabled={} shadow_batches={shadow_batches}",
                            if view.camera == main { "main" } else { "portal" }, view.shadows
                        );
                    }
                }
                if let Some(pages) = &mut room.pages {
                    // Once the room has a prepared main view, a page can leave
                    // warmup as soon as its own draws and casters are ready.
                    let streaming_main = published_main;
                    let mut shadow_became_ready = false;
                    let packed_source = trace_placement_draws
                        .then(|| pages.packed_source().cloned())
                        .flatten();
                    for (id, page) in &mut pages.resident {
                        let previous = page.preparation;
                        let residual_root = page.draws.root;
                        for (draws, preparation) in page.sections_mut() {
                            if let Some(view) = preparation.check()
                                && (if streaming_main == Some(view) {
                                    view_ready(view)?
                                        && match room.sun {
                                            Some(sun) => sunlight.page_ready(sun, view, world, draws, &pipelines)?,
                                            None => true,
                                        }
                                } else {
                                    shadows_for(view)?.is_some()
                                })
                                && placement_ready(view, draws, view.camera == main)?
                            {
                                *preparation = Preparation::Ready(view);
                                pages.spatial.changed(*id);
                                binding_pages.section_changed(room.root, *id);
                                if draws.root != residual_root {
                                    placement_demand_changes.section_changed(room.root, *id);
                                }
                                shadow_became_ready = true;
                                for (entity, _, _) in draws.draws() {
                                    world.entity_mut(entity).remove::<(NoFrustumCulling, DirectionalShadowWarmup)>();
                                }
                                debug!(space = name, ?id, generation = ?room.root, section = ?draws.root, "placement page GPU ready");
                            }
                        }
                        if trace_placement_draws
                            && !previous.ready()
                            && let Preparation::Ready(view) = page.preparation
                            && !page.draws.independent_rigid_draws()
                            && shadows_for(view)?.is_some()
                        {
                            page.confirm_ray(view, extracted_mesh);
                        }
                        if let Some(source) = &packed_source
                            && page.draws.ray_watch.pending()
                            && let Some(view) = page.draws.ray_watch.check()
                            && matches!(page.preparation, Preparation::Ready(raster) if raster == view)
                            && shadows_for(view)?.is_some()
                        {
                            if page.draws.independent_rigid_draws() {
                                if let Some(proofs) = ray_proofs.as_deref_mut() {
                                    proofs.extract(world, ray_draws::Owner {
                                        space: name, room: room.root, layer: room.layer, view,
                                        id: *id, source, revision: room.revision,
                                    }, &mut page.draws, &mut ray_budget, extracted_mesh);
                                }
                            } else if placement_ready(view, &page.draws, false)? {
                                // Only direct mesh pages retain a cooked record for each
                                // physical draw. Other representations keep their raster proof.
                                page.confirm_ray(view, extracted_mesh);
                            }
                        }
                    }
                    if shadow_became_ready {
                        pages.advance_shadow_revision();
                    }
                    if let Some(frame) = readiness_probe
                        && !pages.ready()
                    {
                        for (page, status) in pages.missing_required_pages().take(2) {
                            debug!(target: "mundus_viewer::placement_readiness",
                                frame, space = name, ?page, status, "required placement page");
                            let Some(view) = streaming_main else { continue };
                            let Some(draws) = pages.resident.get(&page).map(|page| &page.draws) else { continue };
                            let color_ready = placement_ready(view, draws, true)?;
                            debug!(target: "mundus_viewer::placement_readiness",
                                frame, ?page, color_ready, "required placement color");
                            let Some(cascades) = room.sun.and_then(|sun| sunlight.cascades(sun, view)) else { continue };
                            for cascade in cascades.flatten() {
                                for (entity, mesh, material) in draws.draws() {
                                    let main = entity.into();
                                    let render = world.get::<RenderEntity>(entity).map(|render| render.id());
                                    if page_shadow_cascade_ready(
                                        cascade.queue, std::iter::once((main, render)),
                                        |id| pipeline_ready(&pipelines, id),
                                        |main, render| sunlight.shadow_ready_without_bin(&cascade, main, render, world, &pipelines),
                                    )? {
                                        continue;
                                    }
                                    let warm = world.get::<DirectionalShadowWarmup>(entity).is_some();
                                    let visible = cascade.visible.is_some_and(|visible| {
                                        visible.entity_pair_is_visible(render.unwrap_or(Entity::PLACEHOLDER), main)
                                            || visible.entity_pair_is_visible(Entity::PLACEHOLDER, main)
                                    });
                                    let warm_pipeline = mesh.and_then(|mesh| sunlight.warmups.pipeline(
                                        cascade.retained, main, mesh, material, world.get::<Lightmap>(entity).is_some(),
                                    ));
                                    debug!(target: "mundus_viewer::placement_readiness",
                                        frame, ?page, ?entity, cascade = ?cascade.retained,
                                        warm, visible, ?mesh, ?material, ?warm_pipeline,
                                        extracted_mesh = ?sunlight.mesh_instances.mesh_asset_id(main),
                                        stock_pipeline = ?sunlight.specialized.get(&cascade.retained)
                                            .and_then(|view| view.get(&main)).map(|entry| entry.0),
                                        no_frustum_culling = world.get::<NoFrustumCulling>(entity).is_some(),
                                        queued = cascade.queue.0.queued_batch(main).is_some(),
                                        "first blocked directional caster");
                                    break;
                                }
                            }
                        }
                    }
                    let ready_view = match room.preparation {
                        Preparation::Ready(view) if pages.ready() => Some(view),
                        _ => None,
                    };
                    if ready_view != pages.announced_view {
                        pages.announced_view = ready_view;
                        if let Some(view) = ready_view {
                            pages.main_ready_once |= view.camera == main;
                            info!(
                                "GPU ready {name} view={} shadows_enabled={} resident_pages={}",
                                if view.camera == main { "main" } else { "portal" },
                                view.shadows,
                                pages.resident.len(),
                            );
                        }
                    }
                }
            }
            Ok(())
        });
    if let Err(err) = result {
        error!("scene draw preparation failed: {err}");
        main_world.write_message(AppExit::error());
    }
}

pub(crate) fn admit_packed_pages(
    mut stream: ResMut<Stream>,
    index: Res<SceneIndex>,
    visual: Res<crate::forest_tier_startup::visual::VisualForestProducts>,
    canopies: Option<Res<crate::forest_tier_startup::regional::RegionalCanopies>>,
    device: Option<Res<RenderDevice>>,
    phase: Option<Res<StreamingPhase>>,
) {
    if let Some(space) = stream.packed_page_admission.take() {
        placement_pages::schedule(
            &mut stream,
            &index,
            None,
            &space,
            None,
            device.as_deref(),
            (Some(&visual), canopies.as_deref()),
            phase.as_deref().copied().unwrap_or_default(),
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Scene streaming declares its ECS resource access"
)]
pub fn stream_spaces(
    mut commands: Commands,
    index: Res<SceneIndex>,
    pilot: Res<Pilot>,
    cameras: (
        crate::main_view::MainViewport,
        Option<Res<crate::forest_view::runtime::ForestRuntime>>,
        Option<Res<Surface>>,
    ),
    mut editor: Option<ResMut<Editor>>,
    mut stream: ResMut<Stream>,
    mut water_materials: ResMut<Assets<StandardWaterMaterial>>,
    exterior: Option<Res<ExteriorView>>,
    local_spot_shadows: Option<Res<crate::config::LocalSpotShadows>>,
    shadows: (
        Option<Res<DirectionalLightShadowMap>>,
        Query<&CascadeShadowConfig>,
        Option<Res<crate::forest_tier_startup::regional::RegionalCanopies>>,
    ),
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut grass: Option<crate::grass::GrassAssets>,
    controls: Option<Res<environment::EnvironmentControls>>,
    acquisition: (Option<Res<RenderDevice>>, Option<Res<StreamingPhase>>),
    mut exit: MessageWriter<AppExit>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.room").entered();
    let (viewport, forest, surface) = cameras;
    let Some(size) = viewport.size() else {
        return;
    };
    let (device, phase) = acquisition;
    let phase = phase.as_deref().copied().unwrap_or_default();
    stream.packed_page_admission = None;
    let aspect = portal::aspect(size);
    let candidate = portal::candidate(&index, &pilot, aspect, stream.crossing_portal.as_deref())
        .filter(|c| c.demand);
    let target = candidate.as_ref().map(|c| c.target.space.as_str());
    let mapped = candidate.as_ref().and_then(|c| {
        Some((
            c.target.space.as_str(),
            c.portal.map_pose(&pilot.space, pilot.pose)?,
        ))
    });
    let exterior = exterior.as_deref().copied().unwrap_or_default();
    let wanted = |s: &str| s == pilot.space || Some(s) == target;
    stream.held_skins.retain(|name, held| {
        wanted(name)
            && editor.as_ref().map_or(0, |e| e.world.scene_revision(name)) == held.author_revision
    });
    let primary_demand = stream
        .held_skins
        .get(&pilot.space)
        .filter(|h| h.revision == stream.requested_placement_revision(&pilot.space))
        .map(|h| h.bytes);
    let budget = u128::from(stream.skin_settings.pose_bytes);
    if let Some(required) = primary_demand
        && required
            + stream
                .resident
                .get(&pilot.space)
                .map_or(0, |room| u128::from(room.pose_bytes()))
            > budget
    {
        error!(
            "main room {} needs {required} logical skin pose bytes, budget {budget}",
            pilot.space
        );
        exit.write(AppExit::error());
        return;
    }
    let preempt_optional =
        primary_demand.is_some_and(|required| required + stream.resident_pose_bytes() > budget);
    let gone: Vec<_> = stream
        .resident
        .iter()
        .filter(|(name, room)| {
            !wanted(name)
                || (preempt_optional && name.as_str() != pilot.space && room.pose_bytes() != 0)
        })
        .map(|(name, _)| name.clone())
        .collect();
    for name in gone {
        let room = stream.resident.remove(&name).unwrap();
        stream.release_room(&name, room, &mut commands);
        stream.placement_revision += 1;
        if let Some(e) = editor.as_deref_mut() {
            e.world.evict_scene(&name);
            stream.note_authoring("evict", None, &name, (0, 0), Some(e), &mut exit);
        }
        info!("release {name}");
    }
    stream.failed.retain(|name, generation| {
        wanted(name) && editor.as_ref().map_or(0, |e| e.world.scene_revision(name)) == *generation
    });
    let attempt = stream.placement_step.take();
    let shadow_override = controls.as_ref().and_then(|c| c.shadow_override);
    let all = stream.require_all_placement_pages;
    let regional_coverage =
        forest
            .as_deref()
            .zip(surface.as_deref())
            .and_then(|(forest, surface)| {
                let room = stream.resident.get(&pilot.space)?;
                if all
                    || editor.is_some()
                    || room.pages.as_ref()?.packed_source().is_none()
                    || stream.ray_environment.is_some()
                    || target == Some(pilot.space.as_str())
                {
                    return None;
                }
                Some(forest.regional_donor_cells(surface.main_camera, room.root, &stream))
            });
    let (shadow_map, cascades, canopies) = shadows;
    // The renderer can clamp the authored shadow map size to the device limit.
    let shadow_map_size = shadow_map
        .as_ref()
        .map_or_else(|| DirectionalLightShadowMap::default().size, |map| map.size)
        .min(
            device
                .as_ref()
                .map_or(usize::MAX, |d| d.limits().max_texture_dimension_2d as usize),
        );
    let mut regional_donors = regional_coverage.unwrap_or_default();
    let mut regional_color = regional_donors
        .iter()
        .filter_map(|(&cell, grant)| (grant.complete && !grant.stock_needed).then_some(cell))
        .collect();
    let can_use_canopy = !all
        && editor.is_none()
        && stream.ray_environment.is_none()
        && target != Some(pilot.space.as_str());
    let mut refreshed_catalogs = 0;
    for (name, room) in &mut stream.resident {
        let Some(pages) = &mut room.pages else {
            continue;
        };
        if pages.is_authoring() && room.revision != room.requested_revision {
            let Some(scene) = editor.as_ref().and_then(|editor| editor.world.scene(name)) else {
                error!(
                    space = name,
                    "placement page catalog lost its authored scene"
                );
                exit.write(AppExit::error());
                return;
            };
            let space = index.space(name).expect("resident authored space");
            if let Err(error) =
                pages.update_authoring(scene, space, &index, room.requested_revision)
            {
                error!(space = name, %error, "updating authored placement page catalog");
                exit.write(AppExit::error());
                return;
            }
            room.revision = room.requested_revision;
            refreshed_catalogs += 1;
        }
        let main = name == &pilot.space;
        let (eye, far) = if main {
            (pilot.pose, exterior.main_far())
        } else if let Some((_, eye)) = mapped.filter(|(target, _)| *target == name) {
            (
                eye,
                PerspectiveProjection::default()
                    .far
                    .max(exterior.main_far()),
            )
        } else {
            continue;
        };
        let attempted = attempt.as_ref().and_then(|(space, eye, portal)| {
            if space == name {
                Some(*eye)
            } else {
                portal
                    .as_ref()
                    .filter(|(space, _)| space == name)
                    .map(|(_, eye)| *eye)
            }
        });
        let sun = pages
            .sun
            .filter(|sun| shadow_override.unwrap_or(sun.shadows))
            .map(|sun| (sun.direction, sun.shadow_distance));
        // In a settled room C0 and C1 protect the nearby receivers during
        // motion. Those receivers can also sample C2 in the split overlap.
        let motion_sun = sun
            .and(room.sun)
            .and_then(|sun| cascades.get(sun).ok())
            .and_then(|cascades| match cascades.bounds.as_slice() {
                [_, second, third, ..] => Some(placement_pages::MotionSunCoverage {
                    receiver_far: *second,
                    sample_cascade_far: *third,
                }),
                _ => None,
            });
        // A portal destination can become the main eye on this very step.
        let mirror_height = exterior.water.and_then(|water| {
            water
                .planar_height_meters
                .filter(|_| !room.water_draws.is_empty())
        });
        pages.set_regional_color(if main {
            std::mem::take(&mut regional_color)
        } else {
            BTreeSet::new()
        });
        pages.set_regional_donors(if main {
            std::mem::take(&mut regional_donors)
        } else {
            BTreeMap::new()
        });
        let primary_canopy = (main && can_use_canopy)
            .then(|| {
                let light = sun.and(room.sun)?;
                let [_, _, before_c3_far, c3_far] = cascades.get(light).ok()?.bounds.as_slice()
                else {
                    return None;
                };
                if !before_c3_far.is_finite()
                    || *before_c3_far <= 0.
                    || !c3_far.is_finite()
                    || c3_far <= before_c3_far
                {
                    return None;
                }
                let coverage = canopies.as_deref()?.stock_coverage(
                    room.root,
                    pages.packed_source()?,
                    surface.as_deref()?.main_camera,
                    light,
                    eye,
                    room.sun_revision,
                );
                Some(placement_pages::PrimaryCanopyDemand {
                    before_c3_far: *before_c3_far,
                    coverage,
                })
            })
            .flatten();
        let demand_changed = pages.demand_with_canopy(
            name,
            eye,
            attempted,
            placement_pages::ViewSettings {
                far,
                aspect,
                sun,
                all,
                mirror_height,
                proposed_sun: room.sun_updates.proposed_direction(),
                motion_sun,
                shadow_map_size,
            },
            primary_canopy,
        );
        pages.record_demand_receipts(name, room.root, main, demand_changed);
    }
    stream.placement_revision += refreshed_catalogs;
    placement_pages::reclaim_model_page(
        &mut stream,
        &pilot.space,
        mapped.map(|(name, _)| name),
        &mut commands,
    );
    let page_allowance = stream.placement_page_apply_budget;
    let page_allowance = phase.repay(&mut stream.page_apply_debt, page_allowance);
    placement_pages::poll(
        &mut stream,
        &pilot.space,
        page_allowance,
        &mut commands,
        &mut exit,
    );
    let requested = stream
        .inflight
        .as_ref()
        .map_or(0, |l| stream.requested_placement_revision(&l.space));
    if let Some(load) = stream.inflight.as_mut() {
        load.cancelled |= !wanted(&load.space)
            || load.revision != requested
            || (load.source == "authoring"
                && editor
                    .as_ref()
                    .is_some_and(|e| e.world.scene_revision(&load.space) != load.author_revision));
        if let Some(result) = block_on(poll_once(&mut load.task)) {
            let load = stream.inflight.take().expect("polled active load");
            let work = (
                result.raw_bytes,
                result
                    .result
                    .as_ref()
                    .ok()
                    .and_then(|r| match r {
                        LoadedRoom::Admission(_, authoring) => authoring.as_ref(),
                        LoadedRoom::Refresh(_) => None,
                    })
                    .and_then(|a| a.scene().terrain.as_ref())
                    .map_or(0, |t| {
                        t.samples.capacity() * size_of::<mundus_world::TerrainSample>()
                    }),
            );
            let mut event = "discard";
            if load.cancelled || result.invalidated_surfaces(&load.changed_surface_bases) {
                stream.discarded += 1;
                info!("discard {}", load.space);
            } else {
                match result.result {
                    Ok(LoadedRoom::Refresh(poses)) => {
                        let room = stream
                            .resident
                            .get_mut(&load.space)
                            .expect("current pose request");
                        authoring::apply_poses(
                            &mut room.placements,
                            &mut room.preparation,
                            &load.space,
                            poses,
                            &mut commands,
                        );
                        room.revision = load.revision;
                        room.direct_surface_bases = result.direct_surface_bases;
                        stream.placement_revision += 1;
                        event = "refresh";
                    }
                    Ok(LoadedRoom::Admission(room, authoring)) => {
                        let required = room.placements.pose_bytes;
                        let available = stream.available_pose_bytes();
                        if required > available {
                            info!(
                                "skin_budget_hold space={} required={required} available={available} budget={budget}",
                                load.space
                            );
                            stream.held_skins.insert(
                                load.space.clone(),
                                HeldSkins {
                                    bytes: required,
                                    revision: load.revision,
                                    author_revision: load.author_revision,
                                },
                            );
                            return;
                        }
                        stream.held_skins.remove(&load.space);
                        let Some(layer) = stream.layer_for_publish(&load.space) else {
                            error!("no render layer available for {}", load.space);
                            exit.write(AppExit::error());
                            return;
                        };
                        let layers = RenderLayers::layer(layer);
                        let light_layers = if room.terrain.is_some() {
                            layers.clone().with(terrain_preview_layer(layer))
                        } else {
                            layers.clone()
                        };
                        if let Some(a) = authoring
                            && !editor
                                .as_deref_mut()
                                .expect("authoring request")
                                .world
                                .install_scene(*a)
                        {
                            stream.discarded += 1;
                            stream.note_authoring(
                                "discard",
                                Some(&load),
                                &load.space,
                                work,
                                editor.as_deref(),
                                &mut exit,
                            );
                            return;
                        }
                        event = "install";
                        let mut water_draws = Vec::with_capacity(room.water.len());
                        let mut sun_entity = None;
                        let mut ray_spot = None;
                        let mut managed_spots = Vec::new();
                        let root = commands
                            .spawn((Transform::default(), Visibility::default()))
                            .with_children(|parent| {
                                if let Some(sun) = &room.sun {
                                    sun_entity = Some(
                                        parent
                                            .spawn((
                                                environment::sunlight(sun, exterior),
                                                light_layers.clone(),
                                            ))
                                            .id(),
                                    );
                                }
                                let local_lights = room.local_lights.as_ref();
                                let light_space: Arc<str> = Arc::from(load.space.as_str());
                                for point in local_lights
                                    .into_iter()
                                    .flat_map(|lights| &lights.point_lights)
                                {
                                    parent.spawn((
                                        environment::point_light(point),
                                        layers.clone(),
                                        local_lights::RoomLight::new(
                                            light_space.clone(),
                                            point.shadows,
                                        ),
                                    ));
                                }
                                for spot in local_lights
                                    .into_iter()
                                    .flat_map(|lights| &lights.spot_lights)
                                {
                                    let managed = local_spot_shadows.is_some() && spot.shadows;
                                    let mut light = parent.spawn((
                                        environment::spotlight(spot, managed),
                                        layers.clone(),
                                        local_lights::RoomLight::new(
                                            light_space.clone(),
                                            spot.shadows,
                                        ),
                                    ));
                                    if managed {
                                        light
                                            .insert(crate::render::local_spot_shadows::ManagedSpot);
                                        managed_spots.push(light.id());
                                    }
                                    if stream.ray_spot_id.as_deref() == Some(spot.id.as_str()) {
                                        ray_spot = Some(light.id());
                                    }
                                    if spot.volumetric {
                                        light.insert(environment::AuthoredVolumetricSpot);
                                    }
                                }
                                for (mesh, mut material, plane) in room.water {
                                    if let Some(water) = exterior.water {
                                        material.base.perceptual_roughness = water.roughness;
                                        material.extension.screen_reflections =
                                            water.screen_reflections;
                                        material.extension.planar_reflections =
                                            water.planar_height_meters.is_some()
                                                && plane.as_ref().and_then(|p| p.horizontal_height)
                                                    == water.planar_height_meters;
                                    }
                                    let mesh = meshes.add(mesh);
                                    let material = water_materials.add(material);
                                    let ids = (mesh.id(), material.id().untyped());
                                    let mut entity = parent.spawn((
                                        Mesh3d(mesh),
                                        MeshMaterial3d(material),
                                        Transform::IDENTITY,
                                        layers.clone(),
                                        NotShadowCaster,
                                    ));
                                    // Fog and reflections consume the same authored water bounds.
                                    if let Some(plane) = plane {
                                        entity.insert(plane);
                                    }
                                    water_draws.push((entity.id(), Some(ids.0), ids.1));
                                }
                            })
                            .id();
                        if let Some(page) = room.flat_grass {
                            if let Some(assets) = grass.as_mut() {
                                page.spawn(&mut commands, assets, root, layers.clone());
                            } else {
                                error!("grass assets are unavailable for {}", load.space);
                                exit.write(AppExit::error());
                            }
                        }
                        info!(
                            "publish {} water_surfaces={} grass_patches={} sun={} authored_shadows={}",
                            load.space,
                            water_draws.len(),
                            room.grass_patch_count,
                            room.sun.is_some(),
                            room.sun.as_ref().is_some_and(|s| s.shadows)
                        );
                        let placements = spawn_placements(
                            &load.space,
                            root,
                            &layers,
                            None,
                            None,
                            stream.packed_editor_picking.then_some(0),
                            room.placements,
                            room.static_batches,
                            &index,
                            stream.static_mesh_batch_spatial_lod,
                            stream.planar_lods,
                            stream.static_mesh_batch_deferred,
                            None,
                            &mut commands,
                            &mut stream.placement_assets,
                            &mut meshes,
                            &mut materials,
                        );
                        let room = Resident {
                            mounted_skin: room.mounted_skin,
                            terrain: room.terrain,
                            terrain_draws: default(),
                            water_draws,
                            coverage_ready: false,
                            terrain_display: TerrainDisplay::Waiting,
                            sun: sun_entity,
                            ray_spot,
                            root,
                            layer,
                            revision: load.revision,
                            requested_revision: load.revision,
                            sun_updates: sun::SunUpdates::new(room.sun),
                            sun_revision: 0,
                            managed_spots: (!managed_spots.is_empty())
                                .then(|| managed_spots.into()),
                            terrain_revision: 0,
                            preparation: Preparation::default(),
                            placements,
                            pages: room.page_source.map(PageRoom::new),
                            direct_surface_bases: result.direct_surface_bases,
                        };
                        let mut room = room;
                        if let Some(exclusion) = stream.editing_exclusion.as_ref()
                            && exclusion.space == load.space
                            && let Some(pages) = room.pages.as_mut()
                        {
                            pages.set_editor_exclusion(
                                Some((exclusion.page, exclusion.id.clone())),
                                stream.edit_epoch,
                            );
                        }
                        if let Some(previous) = stream.resident.insert(load.space.clone(), room) {
                            stream.release_room(&load.space, previous, &mut commands);
                        }
                        stream.rebuild_record_rooms.remove(&load.space);
                        if let Some(placement_epoch) =
                            stream.mounted_placement_authority(&load.space)
                            && let Some((_, pages)) = stream.placement_page_source(&load.space)
                        {
                            info!(
                                space = %load.space,
                                source_epoch = %blake3::Hash::from_bytes(placement_epoch),
                                placements = pages.placement_count(),
                                "mounted effective packed placements"
                            );
                        }
                        let stream = &mut *stream;
                        let room = &stream.resident[&load.space].placements;
                        if room.pose_bytes != 0 {
                            stream.skin_installs.admit(
                                &Arc::from(load.space.as_str()),
                                None,
                                room.mesh_groups.iter().filter_map(|(&slot, group)| {
                                    group.installed_skins.map(|_| slot)
                                }),
                            );
                        }
                        room.log_batches("install", &load.space);
                        stream.placement_revision += 1;
                    }
                    Err(err) => {
                        event = "failure";
                        error!("loading {}: {err}", load.space);
                        if load.space == pilot.space && !stream.resident.contains_key(&load.space) {
                            exit.write(AppExit::error());
                        }
                        stream
                            .failed
                            .insert(load.space.clone(), load.author_revision);
                    }
                }
            }
            stream.note_authoring(
                event,
                Some(&load),
                &load.space,
                work,
                editor.as_deref(),
                &mut exit,
            );
        }
    }
    if stream.inflight.is_some() {
        return;
    }
    // All result payloads have been published or dropped. Save validation and room reads share
    // this admission point so the next room cannot overlap a temporary validation scene.
    if let Some(e) = editor.as_deref_mut()
        && let Err(err) = stream.service_save(e)
    {
        error!("authoring save evidence: {err}");
        exit.write(AppExit::error());
        return;
    }
    let next = std::iter::once(pilot.space.as_str())
        .chain(target)
        .find(|s| {
            (*s == pilot.space || stream.resident.contains_key(&pilot.space))
                && !stream.held_skins.get(*s).is_some_and(|h| {
                    h.revision == stream.requested_placement_revision(s)
                        && h.bytes > stream.available_pose_bytes()
                })
                && !stream.failed.contains_key(*s)
                && !stream
                    .resident
                    .get(*s)
                    .is_some_and(|r| r.revision == r.requested_revision)
        });
    let Some(name) = next else {
        let plan_before_stock = !all
            && editor.is_none()
            && target.is_none()
            && stream.ray_environment.is_none()
            && forest.is_some()
            && surface.is_some()
            && stream.resident.get(&pilot.space).is_some_and(|room| {
                room.pages
                    .as_ref()
                    .and_then(PageRoom::packed_source)
                    .is_some()
            });
        if plan_before_stock {
            stream.packed_page_admission = Some(pilot.space.clone());
        } else if stream.has_placement_pages(&pilot.space)
            || target.is_some_and(|target| stream.has_placement_pages(target))
        {
            placement_pages::schedule(
                &mut stream,
                &index,
                editor.as_deref(),
                &pilot.space,
                target,
                device.as_deref(),
                (None, None),
                phase,
            );
        }
        return;
    };
    if !stream.page_work.is_empty() {
        // A full room planner takes the same global static instance allowance.
        // Drain page reservations before dispatching it.
        return;
    }
    let Some(space) = index.space(name) else {
        return;
    };
    let space = space.clone();
    let author_revision = editor.as_ref().map_or(0, |e| e.world.scene_revision(name));
    let input = if let Some(e) = &editor {
        if let Some(scene) = e.world.scene(name)
            && !stream.rebuild_record_rooms.contains(name)
        {
            Some(authoring::EditorInput::Resident(
                scene.placements.clone(),
                stream
                    .resident
                    .get(name)
                    .map(|room| room.placements.authoring_snapshot()),
            ))
        } else {
            match e.world.begin_scene_load(name) {
                Ok(request) => Some(authoring::EditorInput::Load(
                    request,
                    stream.editor_forest_leaf_bases(name),
                )),
                Err(err) => {
                    error!("authoring request for {name}: {err}");
                    exit.write(AppExit::error());
                    return;
                }
            }
        }
    } else {
        None
    };
    let vfs = Arc::clone(&stream.vfs);
    let slots = Arc::clone(&index.2);
    let canonical = Arc::clone(&index.3);
    let index = Arc::clone(&index.0);
    let capacity =
        if input.is_some() || index.representation == mundus_world::WorldRepresentation::Cooked {
            stream.static_batch_capacity(device.as_deref())
        } else {
            0
        };
    let cell_meters = stream.static_mesh_batch_cell_meters;
    let ray_environment = stream.ray_environment.clone();
    let selected_pages = stream
        .selected_placement_source(name)
        .map(|(pages, _)| pages.clone());
    let package_terrain = stream.package_terrain.get(name).cloned();
    if selected_pages.is_some() && input.is_some() {
        error!("selected cooked placement room {name} also has an editor source");
        exit.write(AppExit::error());
        return;
    }
    let delay = stream.delay;
    let packed_editor_picking = stream.packed_editor_picking;
    let model_page_budget = stream.model_page_budget.clone();
    let model_page_pool = stream.model_page_pool.clone();
    info!("request {name}");
    stream.requested += 1;
    let load = Load {
        id: u64::from(stream.requested),
        space: name.to_owned(),
        revision: stream.requested_placement_revision(name),
        source: input.as_ref().map_or("runtime", |i| i.source()),
        author_revision,
        cancelled: false,
        changed_surface_bases: BTreeSet::new(),
        task: IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let mut raw_bytes = 0;
            let result = if let Some(input) = input {
                input.prepare(
                    &vfs,
                    &space,
                    &index,
                    &slots,
                    &mut raw_bytes,
                    ray_environment.as_ref(),
                )
            } else {
                placement_pages::read_room(
                    &vfs,
                    &space,
                    &canonical,
                    &index,
                    &slots,
                    ray_environment.as_ref(),
                    selected_pages,
                    packed_editor_picking,
                    package_terrain.as_ref(),
                )
                .and_then(|paged| match paged {
                    Some(room) => Ok(room),
                    None => read_runtime_with_terrain(
                        &vfs,
                        &space,
                        &index,
                        &slots,
                        ray_environment.as_ref(),
                        package_terrain.as_ref(),
                    ),
                })
                .map(|room| LoadedRoom::Admission(room, None))
            };
            let result = result.and_then(|mut loaded| {
                if let LoadedRoom::Admission(room, _) = &mut loaded {
                    room.static_batches = batches::BatchPlan::build(
                        &room.placements,
                        &index,
                        &slots,
                        batches::BatchSettings {
                            origin: space.bounds.min,
                            cell_meters,
                            capacity,
                            model_page_budget,
                            model_page_pool,
                            forest_leaves: None,
                        },
                    );
                    room.local_lights =
                        mundus_world::LocalLights::read(&space, |key| vfs.read(key))
                            .map_err(|error| error.to_string())?;
                }
                Ok(loaded)
            });
            let direct_surface_bases = match &result {
                Ok(LoadedRoom::Admission(room, _)) if room.page_source.is_none() => {
                    records_materials::DirectSurfaceBases::collect(&room.placements.records, &slots)
                }
                Ok(LoadedRoom::Refresh(poses)) => poses.direct_surface_bases(&slots),
                _ => default(),
            };
            LoadResult {
                raw_bytes,
                result,
                direct_surface_bases,
            }
        }),
    };
    stream.note_authoring(
        "request",
        Some(&load),
        name,
        (0, 0),
        editor.as_deref(),
        &mut exit,
    );
    stream.inflight = Some(load);
}

#[expect(
    clippy::too_many_arguments,
    reason = "Placement draw publication shares the scene asset stores"
)]
fn spawn_placements(
    name: &str,
    root: Entity,
    layers: &RenderLayers,
    mut packed_shadow_proofs: Option<placement_pages::PackedShadowProofs>,
    authored_ordinals: Option<&Arc<[usize]>>,
    packed_pick_base: Option<u32>,
    prepared: PreparedPlacements,
    batches: batches::BatchPlan,
    index: &SceneIndex,
    spatial_lod: bool,
    planar_lods: bool,
    deferred: bool,
    forest_singletons: Option<&GroupPlacementBases>,
    commands: &mut Commands,
    shared: &mut PlacementAssets,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<StandardMaterial>,
) -> PlacementDraws {
    if prepared.records.is_empty() {
        return PlacementDraws {
            authored_ray: prepared.ray,
            packed_shadow_proofs,
            ..PlacementDraws::empty(root)
        };
    }
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.placement_draws.commands").entered();
    let mut assets = Vec::new();
    let mut texture_bindings = Vec::new();
    let mut has_blended_draws = false;
    let mut material_pairs = std::collections::HashSet::new();
    let mut mesh_groups = BTreeMap::<usize, MeshGroup>::new();
    let mut material_lod_draws = HashMap::new();
    let mut material_profiles = BTreeMap::new();
    let mut material_profile =
        |base: &mundus_world::BaseObject,
         base_part: (usize, usize),
         ordinal,
         deferred,
         shared: &mut PlacementAssets,
         materials: &mut Assets<StandardMaterial>| {
            (!base.lod_materials.is_empty()).then(|| {
                let id = index.2.lod_material_profiles[&base_part];
                let (profile, _) = material_profiles.entry((id, deferred)).or_insert_with(|| {
                    (
                        shared.lod_material_profile(base, deferred, &index.2, materials),
                        ordinal,
                    )
                });
                Arc::clone(profile)
            })
        };
    let mut placements = Vec::new();
    let authoring = prepared.index.is_authoring();
    let packed_pick_rows =
        packed_pick_base.and_then(|base| packed_picking::Rows::new(base, &prepared.records));
    let pick_tag = |subject| {
        let ordinal = prepared.index.placement_ordinal(subject);
        if let Some(rows) = &packed_pick_rows {
            return rows.tag(ordinal);
        }
        authoring
            .then(|| authored_ordinals.map_or(ordinal, |ordinals| ordinals[ordinal]))
            .and_then(editor_pick_tag)
    };
    let pick_layout = ((authoring || packed_pick_rows.is_some()) && !batches.groups.is_empty())
        .then(|| Arc::new(authoring::DrawLayout::new(&batches)));
    let mut outline_parts = selection_outline::OutlineParts::new(
        authoring || packed_pick_rows.is_some(),
        prepared.index.len(),
        authored_ordinals.cloned(),
    );
    let mut deferred_singletons = 0;
    let mut static_draws = StaticDraws {
        reserved_bytes: batches.reserved_bytes,
        deferred,
        ..default()
    };
    let space_id: Arc<str> = name.into();
    let skinned_root = (prepared.pose_bytes != 0).then(|| {
        commands
            .spawn((Transform::IDENTITY, Visibility::default()))
            .id()
    });
    static_draws.start = assets.len();
    for (batch_index, batch) in batches.groups.into_iter().enumerate() {
        let (ordinal, part) = prepared.index.draw_part(batch.first);
        let p = &prepared.records[ordinal];
        let base_slot = index.2.bases[&p.base];
        let base = &index.0.draw_parts(base_slot)[part];
        let subject = prepared.index.subject(batch.first);
        let mat = shared.material(
            base.color,
            base.alpha,
            subject.textures,
            deferred,
            materials,
        );
        let material = mat.id();
        let poses = batch.instances.pose_lifetime();
        if let Some(page) = batch.instances.page_ref()
            && static_draws
                .model_pages
                .last()
                .is_none_or(|previous| !previous.same_page(&page))
        {
            static_draws.model_pages.push(page);
        }
        if planar_lods && spatial_lod {
            static_draws.planar_scales.push(batch.instances.max_scale());
        }
        if let Some(proofs) = &mut packed_shadow_proofs {
            if let batches::BatchGeometry::Mesh(slot) = batch.geometry {
                if p.marker.is_none() {
                    if !proofs.push(placement_pages::PackedShadowWriter {
                        slot,
                        alpha: base.alpha,
                        texture: subject.textures.base_color(),
                        pose: bevy::math::Affine3A::IDENTITY,
                        instances: Some(poses.clone()),
                        members: batch.count,
                        group_bounds: Some(batch.bounds),
                    }) {
                        packed_shadow_proofs = None;
                    }
                } else {
                    packed_shadow_proofs = None;
                }
            } else {
                packed_shadow_proofs = None;
            }
        }
        let row_tags = pick_layout.as_ref().map(|layout| {
            let tags = layout
                .batch_members(batch_index)
                .iter()
                .map(|&ordinal| pick_tag(ordinal).unwrap_or_default())
                .collect();
            StaticMeshRowTags::new(&batch.instances, tags).expect("one tag per batch member")
        });
        let mut entity = commands.spawn((
            ChildOf(root),
            Transform::IDENTITY,
            MeshMaterial3d(mat),
            layers.clone(),
            batch.instances,
            batch.bounds,
            NoAutoAabb,
            NoAutomaticBatching,
        ));
        if let Some(row_tags) = row_tags {
            entity.insert(row_tags);
        }
        if deferred {
            entity.insert(bevy::camera::visibility::GpuFrustumCandidate);
        }
        let mesh = match batch.geometry {
            batches::BatchGeometry::Mesh(slot) => {
                let group = mesh_groups.entry(slot).or_default();
                group.draws.push(assets.len());
                if let Some(profile) = material_profile(
                    base,
                    (base_slot, part),
                    batch.first,
                    deferred,
                    shared,
                    materials,
                ) {
                    let draw = assets.len();
                    let mut representation = MaterialLodDraw {
                        profile,
                        ordinal: batch.first,
                        batch: None,
                        startup_wanted: 0,
                        active_level: None,
                    };
                    representation.update_batch(batch.bounds, batch.max_member_widths, batch.count);
                    material_lod_draws.insert(draw, representation);
                    group.material_draws.push(draw);
                }
                if spatial_lod {
                    group.spatial_count += 1;
                }
                None
            }
            batches::BatchGeometry::Primitive(slot) => {
                let BaseGeometry::Primitive { primitive } = &base.geometry else {
                    unreachable!("prepared primitive batch");
                };
                let mesh =
                    shared.primitive(slot, *primitive, subject.textures.has_normal(), meshes);
                let id = mesh.id();
                entity.insert(Mesh3d(mesh));
                Some(id)
            }
        };
        let entity = entity.id();
        if let BaseAlpha::Mask { cutoff } = base.alpha {
            debug!(target: "mundus_mask_pages",
                space = %name, representative = %p.id,
                entity_bits = entity.to_bits(), count = batch.count,
                geometry = if mesh.is_some() { "primitive" } else { "mesh" },
                cutoff_bits = cutoff.to_bits(), texture_slot = ?subject.textures.base_color(),
                "mask batch installed"
            );
        }
        assets.push((entity, mesh, material));
        static_draws.counts.push(batch.count);
        static_draws.poses.push(poses);
        static_draws.mesh_slots.push(match batch.geometry {
            batches::BatchGeometry::Mesh(slot) => Some(slot),
            batches::BatchGeometry::Primitive(_) => None,
        });
        if spatial_lod {
            static_draws.lods.push(
                matches!(batch.geometry, batches::BatchGeometry::Mesh(_))
                    .then(|| SpatialDraw::new(batch.bounds, batch.max_member_widths, batch.count)),
            );
        }
    }
    let mut skinned_bounds = prepared.skinned_bounds.into_iter().peekable();
    for (placement_ordinal, p) in prepared.records.into_iter().enumerate() {
        let p = Arc::new(p);
        if p.marker.is_some() {
            packed_shadow_proofs = None;
        }
        let base_slot = index.2.bases[&p.base];
        let parts = index.0.draw_parts(base_slot);
        for (part, ordinal) in prepared.index.draw_range(placement_ordinal).enumerate() {
            let subject = prepared.index.subject(ordinal);
            let base = &parts[part];
            let draw = if let Some(&Some(batch)) = batches.by_ordinal.get(ordinal) {
                static_draws.start + batch
            } else {
                let blended = matches!(base.alpha, BaseAlpha::Blend { .. });
                has_blended_draws |= blended;
                let forest_deferred = deferred
                    && parts.len() == 1
                    && forest_singletons.is_some_and(|bases| bases.contains(&p.base))
                    && p.marker.is_none()
                    && subject
                        .mesh
                        .is_some_and(|slot| index.0.meshes()[slot].skin.is_none())
                    && matches!(base.alpha, BaseAlpha::Opaque {} | BaseAlpha::Mask { .. });
                deferred_singletons += usize::from(forest_deferred);
                let mat = shared.material(
                    base.color,
                    base.alpha,
                    subject.textures,
                    forest_deferred,
                    materials,
                );
                let material = mat.id();
                let skin_bounds = skinned_bounds
                    .next_if(|(i, _)| *i == ordinal)
                    .map(|(_, bounds)| bounds);
                let (placement_transform, placement_root) = if skin_bounds.is_some() {
                    (
                        crate::skin::placed_transform(p.pose),
                        skinned_root.expect("admitted skinned placement"),
                    )
                } else {
                    (transform(p.pose), root)
                };
                if let Some(proofs) = &mut packed_shadow_proofs {
                    let logical_mesh = subject.mesh.filter(|&slot| {
                        index.0.meshes()[slot].skin.is_none()
                            && p.marker.is_none()
                            && !matches!(base.alpha, BaseAlpha::Blend { .. })
                    });
                    if let Some(slot) = logical_mesh {
                        if !proofs.push(placement_pages::PackedShadowWriter {
                            slot,
                            alpha: base.alpha,
                            texture: subject.textures.base_color(),
                            pose: placement_transform.compute_affine(),
                            instances: None,
                            members: 1,
                            group_bounds: None,
                        }) {
                            packed_shadow_proofs = None;
                        }
                    } else {
                        packed_shadow_proofs = None;
                    }
                }
                let mut entity = commands.spawn((
                    ChildOf(placement_root),
                    MeshMaterial3d(mat),
                    placement_transform,
                    layers.clone(),
                    PlacementIdentity {
                        space: space_id.clone(),
                        record: p.clone(),
                    },
                ));
                if let Some(tag) = pick_tag(ordinal) {
                    entity.insert(MeshTag::new(tag));
                }
                if blended {
                    entity.insert(NotShadowCaster);
                }
                let draw = assets.len();
                let mesh = match &base.geometry {
                    BaseGeometry::Primitive { primitive } => {
                        let mesh = shared.primitive(
                            base_slot,
                            *primitive,
                            subject.textures.has_normal(),
                            meshes,
                        );
                        let id = mesh.id();
                        entity.insert(Mesh3d(mesh));
                        Some(id)
                    }
                    BaseGeometry::Mesh { .. } => {
                        let slot = subject.mesh.expect("prepared mesh placement");
                        let group = mesh_groups.entry(slot).or_default();
                        if let Some(profile) = material_profile(
                            base,
                            (base_slot, part),
                            ordinal,
                            forest_deferred,
                            shared,
                            materials,
                        ) {
                            material_lod_draws.insert(
                                draw,
                                MaterialLodDraw {
                                    profile,
                                    ordinal,
                                    batch: None,
                                    startup_wanted: 0,
                                    active_level: None,
                                },
                            );
                            group.material_draws.push(draw);
                        }
                        if let Some(bounds) = skin_bounds {
                            entity.insert((bounds, NoAutoAabb));
                            group.installed_skins = Some(0);
                        } else {
                            let local = index.0.meshes()[slot].bounds;
                            entity.insert(bevy::camera::primitives::Aabb::from_min_max(
                                local.min.into(),
                                local.max.into(),
                            ));
                        }
                        group.draws.push(draw);
                        None
                    }
                    BaseGeometry::MeshParts { .. } => {
                        unreachable!("checked drawn parts are leaves")
                    }
                };
                assets.push((entity.id(), mesh, material));
                draw
            };
            let material = assets[draw].2;
            outline_parts.push(draw, ordinal, pick_layout.as_deref(), &static_draws);
            if let Some(slot) = subject.mesh {
                if let Some(lod) = static_draws.lod_mut(draw) {
                    lod.members.push(placements.len());
                } else {
                    mesh_groups
                        .get_mut(&slot)
                        .expect("published mesh draw")
                        .members
                        .push(placements.len());
                }
                placements.push(MeshPlacement {
                    record: Arc::clone(&p),
                    ordinal: placement_ordinal,
                    subject: ordinal,
                    draw,
                });
            }
            for (role, slot) in subject.textures.iter() {
                if material_pairs.insert((slot, material)) {
                    texture_bindings.push(TextureBinding {
                        role,
                        slot,
                        ordinal,
                        material,
                    });
                }
            }
        }
    }
    debug_assert!(skinned_bounds.next().is_none());
    if deferred_singletons != 0 {
        info!(
            space = name,
            deferred_singletons, "forest deferred source singletons published"
        );
    }
    for (profile, ordinal) in material_profiles.into_values() {
        for texture in profile.alternate_textures(ordinal) {
            if material_pairs.insert((texture.slot, texture.material)) {
                texture_bindings.push(texture);
            }
        }
    }
    for group in mesh_groups
        .values_mut()
        .filter(|group| !group.material_draws.is_empty())
    {
        group.spatial_material_draws = group
            .material_draws
            .iter()
            .filter(|&&draw| static_draws.lod(draw).is_some())
            .count();
        group.deferred_material_batches = group.spatial_material_draws
            == group.material_draws.len()
            && group
                .material_draws
                .iter()
                .all(|draw| material_lod_draws[draw].profile.supports_deferred_color());
        let mut dependencies: Vec<_> = group
            .material_draws
            .iter()
            .flat_map(|draw| material_lod_draws[draw].profile.material_ids())
            .collect();
        dependencies.sort_unstable();
        dependencies.dedup();
        group.material_dependencies = dependencies.into_boxed_slice();
    }
    let texture_slots = texture_bindings
        .iter()
        .map(|b| b.slot)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let binding_materials = mesh_groups
        .values()
        .flat_map(|group| group.material_dependencies.iter().copied())
        .collect();
    PlacementDraws {
        authored_ray: prepared.ray,
        authoring_layout: pick_layout.filter(|_| authoring),
        packed_pick_rows,
        outline_parts,
        ray_watch: default(),
        pose_bytes: prepared.pose_bytes as u64, // already admitted against a u64 budget
        static_draws,
        root,
        mesh_binding_revision: 0,
        forest_projection: None,
        skinned_root,
        index: prepared.index,
        projection_revision: 0,
        motion_binding: None,
        binding_materials,
        detail_offers: Vec::new(),
        texture_slots,
        texture_bindings,
        has_blended_draws,
        mesh_groups,
        material_lod_draws,
        assets,
        mesh_placements: placements,
        packed_shadow_proofs,
    }
}

#[cfg(test)]
fn read_runtime(
    vfs: &Vfs,
    space: &mundus_world::Space,
    index: &mundus_world::NativeWorld,
    slots: &crate::ModelSlots,
    budget: Option<&crate::rtgi::environment::EnvironmentBudget>,
) -> Result<PreparedRoom, String> {
    read_runtime_with_terrain(vfs, space, index, slots, budget, None)
}

fn read_runtime_with_terrain(
    vfs: &Vfs,
    space: &mundus_world::Space,
    index: &mundus_world::NativeWorld,
    slots: &crate::ModelSlots,
    budget: Option<&crate::rtgi::environment::EnvironmentBudget>,
    package_terrain: Option<&crate::terrain::PackageTerrainBinding>,
) -> Result<PreparedRoom, String> {
    let key = &space.scene;
    if index.prepared_scene_fingerprint(&space.id).is_some() {
        return Err(format!(
            "graph space {} is missing its startup placement pages",
            space.id
        ));
    }
    let (mut scene, scene_bytes) = {
        let bytes = {
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.worker.room.read").entered();
            vfs.read(key).map_err(|e| format!("{key}: {e}"))?
        };
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.worker.room.decode").entered();
        (
            SpaceScene::from_bytes(&bytes).map_err(|e| format!("{key}: {e}"))?,
            bytes.len() as u64,
        )
    };
    scene.sun = index.effective_sun(&space.id, scene.sun);
    index
        .check_scene(space, &scene)
        .map_err(|e| format!("{key}: {e}"))?;
    let mut room = prepare_room(scene, space.bounds, false, index, slots, package_terrain)?;
    if let Some(budget) = budget
        && room.placements.pose_bytes != 0
    {
        if room.terrain.is_some() || room.grass_patch_count != 0 || !room.water.is_empty() {
            info!(
                "ray_irradiance mounted_skin_fallback space={} reason=incomplete_environment",
                space.id
            );
        } else {
            room.mounted_skin = room
                .placements
                .records
                .len()
                .checked_mul(size_of::<crate::rtgi::authored::Placed>())
                .and_then(|bytes| budget.reserve(bytes as u64))
                .map(|charge| {
                    Arc::new(crate::rtgi::MountedSkinScene {
                        placements: room.placements.ray_placements(slots),
                        sun: room.sun,
                        scene_bytes,
                        _charge: charge,
                    })
                });
            if room.mounted_skin.is_none() {
                info!(
                    "ray_irradiance mounted_skin_fallback space={} reason=metadata_budget",
                    space.id
                );
            }
        }
    }
    Ok(room)
}

#[cfg(test)]
pub(crate) fn read_mounted_skin_test_scene(
    vfs: &Vfs,
    space: &mundus_world::Space,
    index: &mundus_world::NativeWorld,
    slots: &ModelSlots,
    budget: &crate::rtgi::environment::EnvironmentBudget,
) -> Option<Arc<crate::rtgi::MountedSkinScene>> {
    read_runtime(vfs, space, index, slots, Some(budget))
        .unwrap()
        .mounted_skin
}

fn prepare(
    scene: SpaceScene,
    bounds: mundus_world::Bounds,
    editor: bool,
    index: &mundus_world::NativeWorld,
    slots: &crate::ModelSlots,
) -> Result<PreparedRoom, String> {
    prepare_room(scene, bounds, editor, index, slots, None)
}

fn prepare_room(
    scene: SpaceScene,
    bounds: mundus_world::Bounds,
    editor: bool,
    index: &mundus_world::NativeWorld,
    slots: &crate::ModelSlots,
    package_terrain: Option<&crate::terrain::PackageTerrainBinding>,
) -> Result<PreparedRoom, String> {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.worker.room.prepare").entered();
    let water = scene
        .water_surfaces
        .into_iter()
        .map(|surface| {
            let plane = crate::render::water::WaterBounds::from_vertices(&surface.vertices);
            environment::water(surface).map(|(mesh, material)| (mesh, material, plane))
        })
        .collect::<Result<_, _>>()?;
    let grass_patch_count = scene.grass_patches.len();
    use crate::terrain::{PackageTerrainBinding, PageData, PageSource};
    let terrain = match package_terrain {
        Some(PackageTerrainBinding::Prepared(package)) => Some((
            package.layout,
            if package.editable {
                PageData::InstalledEditor
            } else {
                PageData::Cooked
            },
        )),
        Some(PackageTerrainBinding::Removed) => None,
        None => match (scene.terrain_pages, scene.terrain) {
            (Some(layout), None) => Some((
                layout,
                if editor {
                    PageData::Editor
                } else {
                    PageData::Cooked
                },
            )),
            (None, Some(terrain)) => Some(((&terrain).into(), PageData::Authoring(terrain))),
            (None, None) => None,
            (Some(_), Some(_)) => return Err("conflicting terrain representations".into()),
        },
    };
    let (terrain, flat_grass) = match terrain {
        Some((layout, data)) => (
            Some(Arc::new({
                let source = PageSource::new(layout, data, scene.grass_patches, bounds);
                if let Some(PackageTerrainBinding::Prepared(package)) = package_terrain {
                    source
                        .with_record_appearance(Arc::clone(&package.appearance))
                        .with_sample_inspection(package.inspect_samples)
                } else {
                    source
                }
            })),
            None,
        ),
        None => (
            None,
            crate::grass::flat_room(
                &scene.grass_patches,
                0.0_f32.clamp(bounds.min[1], bounds.max[1]),
            ),
        ),
    };
    Ok(PreparedRoom {
        mounted_skin: None,
        static_batches: batches::BatchPlan::default(),
        placements: PreparedPlacements::new(scene.placements, index, slots, editor)?,
        water,
        sun: scene.sun,
        local_lights: None,
        grass_patch_count,
        flat_grass,
        terrain,
        page_source: None,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum AlphaKey {
    Opaque,
    Mask(u32),
    Blend(u32),
}

impl From<BaseAlpha> for AlphaKey {
    fn from(alpha: BaseAlpha) -> Self {
        match alpha {
            BaseAlpha::Opaque {} => Self::Opaque,
            BaseAlpha::Mask { cutoff } => Self::Mask(material_float_bits(cutoff)),
            BaseAlpha::Blend { opacity } => Self::Blend(material_float_bits(opacity)),
        }
    }
}

fn material_float_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

#[derive(PartialEq, Eq, Hash)]
struct MaterialKey {
    color: [u32; 3],
    textures: MaterialTextures,
    backing_versions: [u64; 3],
    alpha: AlphaKey,
    deferred: bool,
}

impl MaterialKey {
    fn new(
        color: [f32; 3],
        alpha: BaseAlpha,
        textures: MaterialTextures,
        deferred: bool,
        backing_versions: [u64; 3],
    ) -> Self {
        Self {
            color: color.map(material_float_bits),
            textures,
            backing_versions,
            alpha: alpha.into(),
            deferred: deferred && !matches!(alpha, BaseAlpha::Blend { .. }),
        }
    }
}

#[derive(Clone, Copy)]
struct LodMaterialReadiness<'a> {
    prepared: &'a HashSet<AssetId<StandardMaterial>>,
    with_textures: &'a HashSet<AssetId<StandardMaterial>>,
    revisions: &'a HashMap<AssetId<StandardMaterial>, u64>,
    epoch: u64,
}

// Non-owning indices let room/entity handles control asset lifetime. A new
// room can acquire a live shared asset or recreate one after the last unload.
#[derive(Default)]
pub struct PlacementAssets {
    primitives: HashMap<usize, Weak<StrongHandle>>,
    materials: HashMap<MaterialKey, Weak<StrongHandle>>,
    lod_material_profiles: HashMap<MaterialProfileKey, Weak<MaterialProfile>>,
    texture_versions: HashMap<usize, (TextureVersion, u64)>,
    lod_materials: HashMap<AssetId<StandardMaterial>, (Weak<StrongHandle>, MaterialTextures)>,
    lod_material_watch_changed: bool,
    ready_lod_materials: HashSet<AssetId<StandardMaterial>>,
    ready_textured_lod_materials: HashSet<AssetId<StandardMaterial>>,
    lod_material_readiness_revision: Option<(u64, u64)>,
    lod_material_revision: u64,
    lod_readiness_epoch: u64,
    lod_material_revisions: HashMap<AssetId<StandardMaterial>, u64>,
    forest_materials:
        HashMap<usize, BTreeMap<AssetId<StandardMaterial>, (TextureFormat, Weak<StrongHandle>)>>,
}

/// All placements clone the same Bevy strong handle. Reacquiring an
/// independent handle from Assets for each placement uses a u16 counter.
pub(crate) fn shared_asset<K: Eq + std::hash::Hash, A: Asset>(
    cache: &mut HashMap<K, Weak<StrongHandle>>,
    key: K,
    assets: &mut Assets<A>,
    create: impl FnOnce() -> A,
) -> Handle<A> {
    let weak = cache.entry(key).or_default();
    if let Some(handle) = weak.upgrade() {
        return Handle::Strong(handle);
    }
    let handle = assets.add(create());
    let Handle::Strong(strong) = &handle else {
        unreachable!("Assets::add returns a strong handle")
    };
    *weak = Arc::downgrade(strong);
    handle
}

impl PlacementAssets {
    fn material_key(
        &self,
        color: [f32; 3],
        alpha: BaseAlpha,
        textures: MaterialTextures,
        deferred: bool,
    ) -> MaterialKey {
        let backing_versions = textures.versions(|slot| {
            self.texture_versions
                .get(&slot)
                .map_or(0, |(_, revision)| *revision)
        });
        MaterialKey::new(color, alpha, textures, deferred, backing_versions)
    }

    fn lod_material_profile(
        &mut self,
        base: &mundus_world::BaseObject,
        deferred: bool,
        slots: &ModelSlots,
        materials: &mut Assets<StandardMaterial>,
    ) -> Arc<MaterialProfile> {
        let key = MaterialProfileKey::new(base, slots, |color, alpha, textures| {
            self.material_key(color, alpha, textures, deferred)
        });
        if let Some(profile) = self.lod_material_profiles.get(&key).and_then(Weak::upgrade) {
            return profile;
        }
        let profile = Arc::new(MaterialProfile::new(base, deferred, slots, self, materials));
        self.lod_material_profiles
            .insert(key, Arc::downgrade(&profile));
        profile
    }

    fn watch_lod_material(
        &mut self,
        id: AssetId<StandardMaterial>,
        handle: &Arc<StrongHandle>,
        textures: MaterialTextures,
    ) {
        self.lod_materials.entry(id).or_insert_with(|| {
            self.lod_material_watch_changed = true;
            (Arc::downgrade(handle), textures)
        });
    }

    fn observe_lod_materials(&mut self, prepared: impl Fn(AssetId<StandardMaterial>) -> bool) {
        self.lod_material_watch_changed = false;
        let ready = &mut self.ready_lod_materials;
        let mut changed = false;
        self.lod_materials.retain(|&id, (handle, _)| {
            let live = handle.strong_count() != 0;
            let edge = if live && prepared(id) {
                ready.insert(id)
            } else {
                ready.remove(&id)
            };
            if live && edge {
                self.lod_material_revisions
                    .insert(id, self.lod_readiness_epoch + 1);
            } else if !live {
                self.lod_material_revisions.remove(&id);
            }
            changed |= edge;
            live
        });
        if changed {
            self.lod_readiness_epoch += 1;
            self.lod_material_revision += 1;
        }
    }

    fn lod_material_readiness(
        &mut self,
        textures: Option<&TextureStream>,
    ) -> LodMaterialReadiness<'_> {
        let texture_revision = textures.map_or(0, TextureStream::lod_texture_revision);
        let revision = (texture_revision, self.lod_material_revision);
        if self.lod_material_readiness_revision != Some(revision) {
            self.lod_readiness_epoch += 1;
            self.ready_textured_lod_materials.retain(|&id| {
                let keep = self.ready_lod_materials.contains(&id);
                if !keep && self.lod_materials.contains_key(&id) {
                    self.lod_material_revisions
                        .insert(id, self.lod_readiness_epoch);
                }
                keep
            });
            for &id in &self.ready_lod_materials {
                let (_, inputs) = &self.lod_materials[&id];
                let ready = inputs.is_empty()
                    || textures.is_some_and(|stream| stream.lod_material_textures_ready(*inputs));
                let changed = if ready {
                    self.ready_textured_lod_materials.insert(id)
                } else {
                    self.ready_textured_lod_materials.remove(&id)
                };
                if changed {
                    self.lod_material_revisions
                        .insert(id, self.lod_readiness_epoch);
                }
            }
            self.lod_material_readiness_revision = Some(revision);
        }
        LodMaterialReadiness {
            prepared: &self.ready_lod_materials,
            with_textures: &self.ready_textured_lod_materials,
            revisions: &self.lod_material_revisions,
            epoch: self.lod_readiness_epoch,
        }
    }

    fn primitive(
        &mut self,
        slot: usize,
        primitive: Primitive,
        normal_mapped: bool,
        assets: &mut Assets<Mesh>,
    ) -> Handle<Mesh> {
        shared_asset(&mut self.primitives, slot, assets, || {
            let (shape, scale) = if normal_mapped {
                // Generate a UV basis before applying authored dimensions.
                // These shapes keep the same normal and tangent directions
                // when scaled along their principal axes.
                match primitive {
                    Primitive::Box { size } => {
                        (Primitive::Box { size: [1.0; 3] }, Vec3::from_array(size))
                    }
                    Primitive::Cylinder { radius, height } => (
                        Primitive::Cylinder {
                            radius: 1.0,
                            height: 1.0,
                        },
                        Vec3::new(radius, height, radius),
                    ),
                    Primitive::Sphere { radius } => {
                        (Primitive::Sphere { radius: 1.0 }, Vec3::splat(radius))
                    }
                }
            } else {
                (primitive, Vec3::ONE)
            };
            let mut mesh = match shape {
                Primitive::Box { size: [x, y, z] } => Mesh::from(Cuboid::new(x, y, z)),
                Primitive::Cylinder { radius, height } => Mesh::from(Cylinder::new(radius, height)),
                Primitive::Sphere { radius } => Mesh::from(Sphere::new(radius)),
            };
            if normal_mapped {
                mesh.generate_tangents()
                    .expect("unit primitives have triangle UV geometry");
                let Some(bevy::mesh::VertexAttributeValues::Float32x3(positions)) =
                    mesh.attribute_mut(Mesh::ATTRIBUTE_POSITION)
                else {
                    unreachable!("generated primitive positions");
                };
                for position in positions {
                    *position = (Vec3::from_array(*position) * scale).to_array();
                }
            }
            mesh
        })
    }

    fn material(
        &mut self,
        color: [f32; 3],
        alpha: BaseAlpha,
        textures: MaterialTextures,
        deferred_batch: bool,
        assets: &mut Assets<StandardMaterial>,
    ) -> Handle<StandardMaterial> {
        let key = self.material_key(color, alpha, textures, deferred_batch);
        let (alpha_mode, opacity) = match key.alpha {
            AlphaKey::Opaque => (AlphaMode::Opaque, 1.0),
            AlphaKey::Mask(cutoff) => (AlphaMode::Mask(f32::from_bits(cutoff)), 1.0),
            AlphaKey::Blend(opacity) => (AlphaMode::Blend, f32::from_bits(opacity)),
        };
        let deferred = key.deferred;
        let [r, g, b] = key.color.map(f32::from_bits);
        shared_asset(&mut self.materials, key, assets, || StandardMaterial {
            base_color: Color::srgba(r, g, b, opacity),
            alpha_mode,
            base_color_texture: textures.base_color().map(|_| Handle::default()),
            perceptual_roughness: 0.85,
            opaque_render_method: if deferred {
                OpaqueRendererMethod::Deferred
            } else {
                OpaqueRendererMethod::Auto
            },
            ..default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_runtime_checks_the_space_requested_from_loose_and_unpaged_packed_mounts() {
        use mundus_vfs::Mount;
        use mundus_world::{WORLD_INDEX_KEY, WorldIndex, WorldRepresentation};
        use std::{fs, path::Path};

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let assets = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
        let mut header = WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        header.representation = WorldRepresentation::Cooked;
        let index = SceneIndex::new(crate::test_content::world(&assets, Arc::new(header)));
        let courtyard = index.space("courtyard").unwrap();
        let observatory = index.space("observatory").unwrap();
        let mut scene = SpaceScene::from_bytes(&assets.read(&courtyard.scene).unwrap()).unwrap();
        scene.terrain_pages = scene.terrain.take().as_ref().map(Into::into);
        let courtyard_bytes = serde_json::to_vec(&scene).unwrap();
        let observatory_bytes = assets.read(&observatory.scene).unwrap();

        let scratch = tempfile::tempdir().unwrap();
        let loose_root = scratch.path().join("loose");
        let pack = scratch.path().join("pack");
        let courtyard_path = loose_root.join(&courtyard.scene);
        fs::create_dir_all(courtyard_path.parent().unwrap()).unwrap();
        fs::write(loose_root.join(&observatory.scene), &observatory_bytes).unwrap();
        for (payload, swapped) in [(&observatory_bytes, true), (&courtyard_bytes, false)] {
            fs::write(&courtyard_path, payload).unwrap();
            let loose = Vfs::new(vec![Mount::loose(&loose_root).unwrap()]);
            mundus_vfs::publish(&loose, &pack).unwrap();
            let packed = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
            for vfs in [loose, packed] {
                read_runtime(&vfs, observatory, &index.0, &index.2, None).unwrap();
                let result = read_runtime(&vfs, courtyard, &index.0, &index.2, None);
                if swapped {
                    let error = result
                        .err()
                        .expect("accepted observatory at the courtyard key");
                    assert!(
                        error.contains("belongs to observatory, expected courtyard"),
                        "{error}"
                    );
                } else {
                    assert!(result.unwrap().terrain.is_some());
                    let removed = crate::terrain::PackageTerrainBinding::Removed;
                    let effective = read_runtime_with_terrain(
                        &vfs,
                        courtyard,
                        &index.0,
                        &index.2,
                        None,
                        Some(&removed),
                    )
                    .unwrap();
                    assert!(effective.terrain.is_none());
                }
            }
        }
    }

    #[test]
    fn terrain_preview_survives_a_temporarily_uncovered_eye() {
        let mut display = TerrainDisplay::Waiting;
        assert!(!display.publish_preview(false));
        assert!(display.publish_preview(true));
        assert!(display.publish_preview(false));
        assert!(display.publish_preview(true));
    }

    #[test]
    fn incoming_page_waits_for_its_own_current_shadow_work() {
        use bevy::{
            pbr::{ShadowBatchSetKey, ShadowBinKey},
            render::{
                batching::gpu_preprocessing::GpuPreprocessingMode,
                render_phase::{BinnedRenderPhaseType, DrawFunctionId},
            },
        };

        let mut world = World::new();
        let view = RetainedViewEntity::new(world.spawn_empty().id().into(), None, 0);
        let ready_main = world.spawn_empty().id().into();
        let waiting_main = world.spawn_empty().id().into();
        let waiting_render = world.spawn_empty().id();
        let mut phases = ViewBinnedRenderPhases::<Shadow>::default();
        phases.prepare_for_new_frame(view, GpuPreprocessingMode::PreprocessingOnly);
        let phase = phases.get_mut(&view).unwrap();
        phase.add(
            ShadowBatchSetKey {
                pipeline: CachedRenderPipelineId::INVALID,
                draw_function: DrawFunctionId(0),
                material_bind_group_index: None,
                slabs: default(),
            },
            ShadowBinKey {
                asset_id: AssetId::<Mesh>::default().untyped(),
            },
            (waiting_render, waiting_main),
            default(),
            BinnedRenderPhaseType::UnbatchableMesh,
        );

        let mut queue = ViewPendingQueues::default();
        let waiting_pair = (waiting_render, waiting_main);
        queue.current_frame.insert(waiting_pair);
        let ready_page = || std::iter::once((ready_main, None));
        let waiting_page = || std::iter::once((waiting_main, Some(waiting_render)));
        let unexpected_pipeline = |_| panic!("no pipeline should be consulted");
        let ready_without_bin = |_, _| Ok(true);
        assert!(
            page_shadow_cascade_ready(
                (&*phase, &queue),
                ready_page(),
                unexpected_pipeline,
                ready_without_bin
            )
            .unwrap()
        );
        assert!(
            !page_shadow_cascade_ready(
                (&*phase, &queue),
                waiting_page(),
                unexpected_pipeline,
                ready_without_bin
            )
            .unwrap()
        );

        queue.current_frame.remove(&waiting_pair);
        queue.prev_frame.insert(waiting_pair);
        let pending_pipeline = |id| {
            assert_eq!(id, CachedRenderPipelineId::INVALID);
            Ok(false)
        };
        assert!(
            !page_shadow_cascade_ready(
                (&*phase, &queue),
                waiting_page(),
                pending_pipeline,
                ready_without_bin
            )
            .unwrap()
        );
        assert!(
            page_shadow_cascade_ready(
                (&*phase, &queue),
                waiting_page(),
                |_| Ok(true),
                ready_without_bin
            )
            .unwrap()
        );

        phase.remove(waiting_main);
        assert!(
            !page_shadow_cascade_ready(
                (&*phase, &queue),
                waiting_page(),
                unexpected_pipeline,
                |_, _| Ok(false)
            )
            .unwrap()
        );
        assert!(
            page_shadow_cascade_ready(
                (&*phase, &queue),
                waiting_page(),
                unexpected_pipeline,
                ready_without_bin
            )
            .unwrap()
        );
        queue
            .current_frame
            .insert((Entity::PLACEHOLDER, ready_main));
        assert!(
            !page_shadow_cascade_ready(
                (&*phase, &queue),
                ready_page(),
                unexpected_pipeline,
                ready_without_bin
            )
            .unwrap()
        );
    }

    #[test]
    fn normal_mapped_primitives_provide_finite_tangent_bases() {
        let mut shared = PlacementAssets::default();
        let mut meshes = Assets::<Mesh>::default();
        for (slot, primitive) in [
            Primitive::Box {
                size: [1.0e-15, 2.0, 3.0],
            },
            Primitive::Cylinder {
                radius: 2.0,
                height: 4.0,
            },
            Primitive::Sphere { radius: 2.0 },
        ]
        .into_iter()
        .enumerate()
        {
            let handle = shared.primitive(slot, primitive, true, &mut meshes);
            let mesh = meshes.get(handle.id()).unwrap();
            let Some(bevy::mesh::VertexAttributeValues::Float32x4(tangents)) =
                mesh.attribute(Mesh::ATTRIBUTE_TANGENT)
            else {
                panic!("missing tangent attribute for {primitive:?}");
            };
            assert_eq!(tangents.len(), mesh.count_vertices());
            assert!(
                tangents.iter().all(|&[x, y, z, w]| {
                    (Vec3::new(x, y, z).length() - 1.0).abs() < 1.0e-4 && w.abs() == 1.0
                }),
                "invalid tangent on {primitive:?}"
            );
        }
    }

    #[test]
    fn mesh_draw_readiness_matches_cpu_fallback_and_gpu_view_ownership() {
        let mut world = World::new();
        let cameras = [world.spawn_empty().id(), world.spawn_empty().id()];
        assert_eq!(
            drawable_eyes(cameras, None, |_| panic!(
                "CPU path does not need GPU bind groups"
            )),
            cameras.map(Some)
        );
        assert_eq!(drawable_eyes(cameras, Some(false), |_| true), [None, None]);
        assert_eq!(
            drawable_eyes(cameras, Some(true), |e| e == cameras[1]),
            [None, Some(cameras[1])]
        );
        assert_eq!(
            drawable_eyes(cameras, Some(true), |e| e == cameras[0]),
            [Some(cameras[0]), None]
        );
    }

    #[test]
    fn lod_material_readiness_only_invalidates_changed_dependencies() {
        let mut materials = Assets::<StandardMaterial>::default();
        let mut shared = PlacementAssets::default();
        let handles = [
            materials.add(StandardMaterial::default()),
            materials.add(StandardMaterial::default()),
        ];
        for handle in &handles {
            let Handle::Strong(strong) = handle else {
                panic!("new material handle")
            };
            shared.watch_lod_material(handle.id(), strong, MaterialTextures::default());
        }
        let [first, second] = handles.each_ref().map(Handle::id);
        shared.observe_lod_materials(|id| id == first);
        let initial = shared.lod_material_readiness(None);
        let first_ready = initial.revisions[&first];
        assert!(initial.with_textures.contains(&first));
        assert!(!initial.with_textures.contains(&second));

        shared.observe_lod_materials(|_| true);
        let both = shared.lod_material_readiness(None);
        let second_ready = both.revisions[&second];
        assert_eq!(both.revisions[&first], first_ready);
        assert!(second_ready > first_ready);

        shared.observe_lod_materials(|id| id == second);
        let remaining = shared.lod_material_readiness(None);
        assert_eq!(remaining.revisions[&second], second_ready);
        assert!(remaining.revisions[&first] > second_ready);
        assert!(!remaining.with_textures.contains(&first));
    }

    #[test]
    fn repeated_placements_share_one_handle_and_release_it_together() {
        let mut shared = PlacementAssets::default();
        let mut assets = Assets::<StandardMaterial>::default();
        let handles: Vec<_> = (0..=u16::MAX)
            .map(|_| {
                shared.material(
                    [1.; 3],
                    BaseAlpha::default(),
                    MaterialTextures::default(),
                    false,
                    &mut assets,
                )
            })
            .collect();
        let id = handles[0].id();
        assert!(handles.iter().all(|h| h.id() == id));
        assert_eq!(assets.len(), 1);
        drop(handles);
        assert_ne!(
            shared
                .material(
                    [1.; 3],
                    BaseAlpha::default(),
                    MaterialTextures::default(),
                    false,
                    &mut assets
                )
                .id(),
            id
        );
    }

    #[test]
    fn placement_ray_preserves_authored_mesh_endpoints_at_f32_extremes() {
        let mut world = mundus_world::WorldIndex::from_bytes(include_bytes!(
            "../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let cases = [
            (
                "sculpture",
                [16_777_216.0, -1.0, -1.0],
                [16_777_218.0, 1.0, 1.0],
                4.0,
            ),
            ("obelisk", [-2.0e38, -1.0, -1.0], [2.0e38, 1.0, 1.0], 0.0),
        ];
        let records: Vec<_> = cases
            .into_iter()
            .map(|(id, min, max, z)| {
                world
                    .meshes
                    .iter_mut()
                    .find(|mesh| mesh.id == id)
                    .unwrap()
                    .bounds = mundus_world::Bounds { min, max };
                Placement {
                    id: id.into(),
                    base: id.into(),
                    marker: None,
                    origin: None,
                    pose: mundus_world::Pose {
                        translation: [0.0, 0.0, z],
                        ..mundus_world::Pose::IDENTITY
                    },
                }
            })
            .collect();
        let scene = SceneIndex::new(crate::test_content::portal_world(Arc::new(world)));
        let editor = PreparedPlacements::new(records.clone(), &scene.0, &scene.2, true).unwrap();
        let runtime = PreparedPlacements::new(records, &scene.0, &scene.2, false).unwrap();
        for (ordinal, (_, min, max, z)) in cases.into_iter().enumerate() {
            let bounds = editor.index.subject(ordinal).bounds;
            let translation = Vec3::Z * z;
            assert_eq!(
                bounds.world_bounds(),
                [
                    Vec3::from_array(min) + translation,
                    Vec3::from_array(max) + translation,
                ]
            );
            assert!(bounds.center.is_finite() && bounds.radius.is_finite());
        }
        assert!(runtime.index.subject(0).bounds.world_bounds()[1].x < cases[0].2[0]);
        assert!(!runtime.index.subject(1).bounds.world_bounds()[1].is_finite());
    }

    #[test]
    fn placement_material_cache_separates_alpha_modes_and_parameters() {
        let mut shared = PlacementAssets::default();
        let mut assets = Assets::<StandardMaterial>::default();
        let mut handles = Vec::new();
        for (alpha, mode, opacity) in [
            (BaseAlpha::default(), AlphaMode::Opaque, 1.0),
            (BaseAlpha::Mask { cutoff: 0.5 }, AlphaMode::Mask(0.5), 1.0),
            (BaseAlpha::Mask { cutoff: 0.7 }, AlphaMode::Mask(0.7), 1.0),
            (BaseAlpha::Blend { opacity: 0.5 }, AlphaMode::Blend, 0.5),
            (BaseAlpha::Blend { opacity: 1.0 }, AlphaMode::Blend, 1.0),
        ] {
            let handle = shared.material(
                [1.; 3],
                alpha,
                MaterialTextures::new([Some(0), None, None]),
                false,
                &mut assets,
            );
            let again = shared.material(
                [1.; 3],
                alpha,
                MaterialTextures::new([Some(0), None, None]),
                false,
                &mut assets,
            );
            assert_eq!(handle.id(), again.id());
            assert!(!handles.contains(&handle));
            let material = assets.get(&handle).unwrap();
            assert_eq!(material.alpha_mode, mode);
            assert_eq!(material.base_color.alpha(), opacity);
            assert!(material.base_color_texture.is_some());
            assert_eq!(material.opaque_render_method, OpaqueRendererMethod::Auto);
            let batch = shared.material(
                [1.; 3],
                alpha,
                MaterialTextures::new([Some(0), None, None]),
                true,
                &mut assets,
            );
            let same_batch = shared.material(
                [1.; 3],
                alpha,
                MaterialTextures::new([Some(0), None, None]),
                true,
                &mut assets,
            );
            assert_eq!(batch.id(), same_batch.id());
            let batch_material = assets.get(&batch).unwrap();
            assert_eq!(batch_material.alpha_mode, mode);
            assert_eq!(batch_material.base_color.alpha(), opacity);
            assert!(batch_material.base_color_texture.is_some());
            if mode == AlphaMode::Blend {
                assert_eq!(batch.id(), handle.id());
            } else {
                assert_ne!(batch.id(), handle.id());
                assert_eq!(
                    batch_material.opaque_render_method,
                    OpaqueRendererMethod::Deferred
                );
            }
            handles.push(handle);
        }
    }

    #[test]
    fn placement_material_cache_reuses_live_recipes_and_separates_texture_versions() {
        let mut shared = PlacementAssets::default();
        let mut assets = Assets::<StandardMaterial>::default();
        let alpha = BaseAlpha::Mask { cutoff: 0.35 };
        let input = MaterialTextures::only_base_color(Some(0));
        let material = |shared: &mut PlacementAssets, assets: &mut Assets<_>, color| {
            shared.material(color, alpha, input, false, assets)
        };
        let first = material(&mut shared, &mut assets, [0.0, 0.5, 0.5]);
        let second = material(&mut shared, &mut assets, [-0.0, 0.5, 0.5]);
        assert_eq!(first.id(), second.id());
        assert_eq!(assets.len(), 1);
        let changed = material(&mut shared, &mut assets, [1.0, 0.5, 0.5]);
        assert_ne!(first.id(), changed.id());
        assert_eq!(assets.get(&second).unwrap().base_color.to_srgba().red, 0.0);
        let undone = material(&mut shared, &mut assets, [0.0, 0.5, 0.5]);
        assert_eq!(undone.id(), second.id());
        assert_eq!(assets.len(), 2);

        shared.texture_versions.insert(
            0,
            (
                TextureVersion {
                    len: 4,
                    digest: [1; 32],
                },
                1,
            ),
        );
        let reloaded = material(&mut shared, &mut assets, [0.0, 0.5, 0.5]);
        assert_ne!(reloaded.id(), first.id());
        assert_eq!(assets.len(), 3);
    }

    #[test]
    fn changing_camera_shadow_mode_or_reactivating_rtt_requires_a_fresh_render() {
        let mut world = World::new();
        let main = world.spawn_empty().id();
        let portal = world.spawn_empty().id();
        let mut preparation = Preparation::default();
        for (camera, shadows, reactivated) in [
            (main, true, false),
            (portal, true, false),
            (portal, true, true),
            (portal, false, false),
            (portal, true, false),
            (main, true, false),
        ] {
            let view = RoomView { camera, shadows };
            assert!(preparation.assign(view, reactivated));
            assert!(!preparation.ready());
            assert_eq!(preparation.check(), None);
            assert!(!preparation.assign(view, false));
            assert_eq!(preparation.check(), Some(view));
            assert_eq!(preparation.check(), Some(view));
            preparation = Preparation::Ready(view);
            assert!(!preparation.assign(view, false));
            assert!(preparation.ready());
            assert_eq!(preparation.check(), None);
        }
    }

    #[test]
    fn cold_water_keeps_demand_and_restarts_with_a_fresh_link() {
        use crate::render::{MainEye, water};
        use bevy::{
            asset::AssetPlugin,
            camera::Exposure,
            light::DirectionalLightShadowMap,
            pbr::{OpaqueSnapshot, PlanarWaterCapture, PlanarWaterReceiver},
        };

        let mut app = App::new();
        let vfs = Arc::new(Vfs::new(vec![]));
        let terrain = crate::terrain::TerrainStream::new(
            vfs.clone(),
            default(),
            default(),
            crate::config::DEFAULT_TERRAIN_DETAIL_RADIUS_METERS,
            Duration::ZERO,
            None,
        )
        .unwrap();
        let space = "shore";
        let pose = Transform::from_xyz(0., 4., 6.).looking_at(Vec3::new(0., 0., -4.), Vec3::Y);
        let settings = crate::config::ExteriorWater {
            planar_height_meters: Some(0.),
            screen_reflections: true,
            ..default()
        };
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .insert_resource(terrain)
            .init_resource::<Assets<Image>>()
            .init_resource::<DirectionalLightShadowMap>()
            .insert_resource(Pilot {
                space: space.into(),
                pose: crate::pose(pose),
                open: false,
                crossings: 0,
                blocked: 0,
            })
            .insert_resource(crate::config::ExteriorView {
                water: Some(settings),
                ..default()
            });
        crate::memory::install(&mut app, default());
        water::install(&mut app, settings);
        let world = app.world_mut();
        world.spawn((Window::default(), bevy::window::PrimaryWindow));
        let eye = world
            .spawn((
                MainEye,
                Camera::default(),
                Projection::Perspective(default()),
                pose,
                Exposure::default(),
            ))
            .id();
        let portal = world.spawn_empty().id();
        let root = world.spawn_empty().id();
        world.spawn((
            ChildOf(root),
            RenderLayers::layer(1),
            water::WaterBounds::from_vertices(&[[-2., 0., -2.], [2., 0., -2.], [0., 0., -8.]])
                .unwrap(),
        ));
        let mut stream = Stream::new(vfs, Duration::ZERO);
        stream.aperture_ready = true;
        stream
            .resident
            .insert(space.into(), empty_test_room(root, 1));
        world.insert_resource(stream);

        let assert_cold = |world: &mut World| {
            assert!(world.resource::<water::Mirror>().demand().is_some());
            assert!(world.get::<PlanarWaterReceiver>(eye).is_none());
            assert!(world.get::<OpaqueSnapshot>(eye).is_some());
            assert!(
                world
                    .query_filtered::<&Camera, Without<MainEye>>()
                    .iter(world)
                    .all(|camera| !camera.is_active)
            );
        };
        app.update();
        assert_cold(app.world_mut());

        let ready = |camera| {
            Preparation::Ready(RoomView {
                camera,
                shadows: false,
            })
        };
        app.world_mut()
            .resource_mut::<Stream>()
            .resident
            .get_mut(space)
            .unwrap()
            .preparation = ready(portal);
        app.update();
        assert_cold(app.world_mut());

        app.world_mut()
            .resource_mut::<Stream>()
            .resident
            .get_mut(space)
            .unwrap()
            .preparation = ready(eye);
        app.update();
        let first = app.world().get::<PlanarWaterReceiver>(eye).unwrap().0;
        assert_eq!(
            app.world()
                .get::<PlanarWaterCapture>(first.mirror)
                .unwrap()
                .0,
            first
        );
        assert!(app.world().get::<Camera>(first.mirror).unwrap().is_active);

        app.world_mut()
            .resource_mut::<Stream>()
            .placement_changed(space);
        app.update();
        assert_cold(app.world_mut());
        assert!(
            app.world()
                .get::<PlanarWaterCapture>(first.mirror)
                .is_none()
        );

        let mut stream = app.world_mut().resource_mut::<Stream>();
        let room = stream.resident.get_mut(space).unwrap();
        room.revision = room.requested_revision;
        app.update();
        let current = app.world().get::<PlanarWaterReceiver>(eye).unwrap().0;
        assert_ne!(current.mirror, first.mirror);
        assert_eq!(current.mirror_target, first.mirror_target);
        assert!(current.revision > first.revision);
        assert_eq!(
            app.world()
                .get::<PlanarWaterCapture>(current.mirror)
                .unwrap()
                .0,
            current
        );

        let look_away = pose.looking_at(Vec3::new(0., 4., 16.), Vec3::Y);
        app.world_mut().entity_mut(eye).insert(look_away);
        app.update();
        assert!(app.world().resource::<water::Mirror>().demand().is_none());
        assert!(app.world().get::<PlanarWaterReceiver>(eye).is_none());
        assert!(app.world().get::<Camera>(current.mirror).is_none());
        app.world_mut().entity_mut(eye).insert(pose);
        app.update();
        let resumed = app.world().get::<PlanarWaterReceiver>(eye).unwrap().0;
        assert_ne!(resumed.mirror, current.mirror);
        assert_eq!(resumed.mirror_target, current.mirror_target);
        assert!(resumed.revision > current.revision);
    }

    fn empty_test_room(root: Entity, layer: usize) -> Resident {
        Resident {
            mounted_skin: None,
            ray_spot: None,
            sun: None,
            terrain: None,
            terrain_draws: default(),
            water_draws: default(),
            coverage_ready: false,
            terrain_display: TerrainDisplay::Waiting,
            root,
            layer,
            revision: 0,
            requested_revision: 0,
            sun_updates: default(),
            sun_revision: 0,
            managed_spots: None,
            terrain_revision: 0,
            preparation: Preparation::default(),
            placements: PlacementDraws::empty(root),
            pages: None,
            direct_surface_bases: default(),
        }
    }

    #[test]
    fn initial_terrain_coverage_requires_a_room_and_waits_for_its_authored_terrain() {
        use crate::terrain::{PageData, PageSource, TerrainStream};
        use mundus_world::{Bounds, TerrainLayout};

        let vfs = Arc::new(Vfs::new(vec![]));
        let mut stream = Stream::new(vfs.clone(), Duration::ZERO);
        let terrain = TerrainStream::new(
            vfs,
            default(),
            default(),
            crate::config::DEFAULT_TERRAIN_DETAIL_RADIUS_METERS,
            Duration::ZERO,
            None,
        )
        .unwrap();
        assert!(
            !stream
                .initial_terrain_coverage("gallery", Vec3::ZERO, &terrain)
                .ready
        );

        let root = Entity::PLACEHOLDER;
        stream
            .resident
            .insert("gallery".into(), empty_test_room(root, 1));
        let coverage = stream.initial_terrain_coverage("gallery", Vec3::ZERO, &terrain);
        assert!(coverage.ready);
        assert_eq!(coverage.near_required, 0);

        let source = Arc::new(PageSource::new(
            TerrainLayout {
                origin: [0.; 2],
                spacing: 1.,
                dimensions: [TerrainLayout::PAGE_CELLS + 1; 2],
            },
            PageData::Cooked,
            vec![],
            Bounds {
                min: [-1024.; 3],
                max: [1024.; 3],
            },
        ));
        stream.register_test_terrain("yard", root, source);
        assert!(
            !stream
                .initial_terrain_coverage("yard", Vec3::ZERO, &terrain)
                .ready
        );
    }

    #[test]
    fn render_layers_follow_residency_past_sixty_four_world_spaces() {
        let mut stream = Stream::new(Arc::new(Vfs::new(vec![])), Duration::ZERO);
        let mut current = String::from("space-0");
        for number in 1..=257 {
            let next = format!("space-{number}");
            let layer = stream.layer_for_publish(&next).unwrap();
            stream
                .resident
                .insert(next.clone(), empty_test_room(Entity::PLACEHOLDER, layer));
            assert!(!stream.layers(&current).intersects(&stream.layers(&next)));
            assert_eq!(stream.layer_for_publish(&next), Some(layer));
            stream.resident.remove(&current);
            current = next;
        }
        assert_eq!(stream.resident_names().count(), 1);
    }
}
