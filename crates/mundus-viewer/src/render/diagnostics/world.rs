//! Joins request-scoped render command receipts to extracted stream ownership.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use bevy::{
    pbr::{OpaqueSnapshot, PlanarWaterReceiver},
    render::{
        diagnostic::RecordDiagnostics,
        render_phase::{
            CountedGeometry, CountedGeometryJob, DirectionalGeometrySource, GeometryConsumer, GeometryOwnership,
            GeometryPassReceipt, GeometryPassState, ReflectionExportReceipt, ReflectionGeometry, SubmittedGeometry,
            SubmittedMesh,
        },
        renderer::RenderContext,
    },
};

use super::{
    Availability, CameraAtFrame, Mode, Status, World,
    producers::{Receipt, ShadowKey},
    spatial::{self, Class, Location, Map, Mark, Projection},
};
use crate::{
    config::ExteriorView,
    forest_view::runtime::ForestRuntime,
    geometry::{MeshStream, handle_text},
    terrain::{TerrainStream, diagnostics::Snapshot},
};

pub(super) struct Inputs {
    tiers: HashMap<bevy::asset::AssetId<bevy::prelude::Mesh>, Tier>,
    terrain: Option<Snapshot>,
    regional: HashMap<RegionalKey, RegionalBounds>,
    reflection: Reflection,
}

type RegionalKey = (
    bevy::prelude::Entity,
    bevy::asset::AssetId<bevy::prelude::Mesh>,
    u64,
    u32,
);

struct RegionalBounds {
    width: u32,
    bounds: [[f32; 3]; 2],
}

#[derive(Clone, serde::Serialize)]
struct Tier {
    asset: String,
    level: usize,
    generation: u64,
}

#[derive(Default, serde::Serialize)]
struct Reflection {
    screen_configured: bool,
    screen_input_revision: Option<u64>,
    planar_configured: bool,
    awaiting_mirror: bool,
    compact_configured: bool,
    linked_mirror: Option<u64>,
    linked_revision: Option<u64>,
    export: Option<Export>,
    screen_export: Option<Export>,
}

#[derive(serde::Serialize)]
struct Export {
    render_view: u64,
    camera: u64,
    generation: u64,
    capture_frame: u32,
    source_render_frame: Option<u32>,
    issued: bool,
    bound_by_eye: bool,
    history_reprojected: bool,
    history_candidate_render_frame: Option<u32>,
    source_viewport: [u32; 4],
    world_from_view: [[f32; 4]; 4],
    clip_from_view: [[f32; 4]; 4],
}

impl Inputs {
    pub(super) fn extract(
        main: &World,
        modes: &[Mode],
        eye: bevy::prelude::Entity,
        space: &str,
    ) -> Option<Self> {
        if !modes.iter().any(|mode| mode.world()) {
            return None;
        }
        let terrain = modes
            .contains(&Mode::TerrainResidency)
            .then(|| main.resource::<TerrainStream>().diagnostic_pages(space));
        let tiers = main
            .resource::<MeshStream>()
            .diagnostic_mesh_tiers()
            .map(|(id, asset, level, generation)| {
                (
                    id,
                    Tier {
                        asset: asset.into(),
                        level,
                        generation,
                    },
                )
            })
            .collect();
        let water = main
            .get_resource::<ExteriorView>()
            .and_then(|exterior| exterior.water);
        let link = main
            .get::<PlanarWaterReceiver>(eye)
            .map(|receiver| receiver.0);
        let reflection = Reflection {
            screen_configured: water.is_some_and(|water| water.screen_reflections),
            screen_input_revision: main
                .get::<OpaqueSnapshot>(eye)
                .map(|snapshot| snapshot.space_revision),
            planar_configured: water.is_some_and(|water| water.planar_height_meters.is_some()),
            awaiting_mirror: main
                .get_resource::<crate::render::water::Mirror>()
                .is_some_and(|state| state.diagnostic_preparing()),
            compact_configured: water.is_some_and(|water| water.compact_planar.is_some()),
            linked_mirror: link.map(|link| link.mirror.to_bits()),
            linked_revision: link.map(|link| link.revision),
            export: None,
            screen_export: None,
        };
        let regional = if modes.contains(&Mode::MainLod) {
            main.get_resource::<ForestRuntime>()
                .into_iter()
                .flat_map(|forest| forest.diagnostic_regional_bounds(eye))
                .map(|(storage, mesh, generation, indices, width, bounds)| {
                    (
                        (storage, mesh, generation, indices),
                        RegionalBounds { width, bounds },
                    )
                })
                .collect()
        } else {
            HashMap::new()
        };
        Some(Self {
            tiers,
            terrain,
            regional,
            reflection,
        })
    }

    pub(super) fn observer(&self, eye: bevy::prelude::Entity, modes: &[Mode]) -> SubmittedGeometry {
        SubmittedGeometry::new(
            eye,
            self.reflection
                .linked_mirror
                .map(bevy::prelude::Entity::from_bits),
            modes.contains(&Mode::MainLod)
                || modes.contains(&Mode::TerrainResidency)
                || modes.contains(&Mode::ShadowLod),
            modes.contains(&Mode::ShadowLod),
            modes.contains(&Mode::ReflectionLod),
            modes.contains(&Mode::ScreenReflectionSource) || modes.contains(&Mode::ReflectionLod),
        )
    }

    pub(super) fn missing_reflection_source(&self, planar: bool) -> Availability {
        let reflection = &self.reflection;
        if !planar {
            return if !reflection.screen_configured {
                Availability::new(Status::Disabled, Some("water screen-space reflections are disabled"))
            } else if reflection.screen_input_revision.is_none() {
                Availability::new(Status::Disabled, Some("this camera has no active main-eye water SSR source"))
            } else {
                Availability::pending("main-eye HDR opaque color and depth export is preparing")
            };
        }
        if reflection.compact_configured {
            Availability::unsupported("compact planar donor has no native mirror geometry receipt")
        } else if reflection.linked_mirror.is_some() {
            Availability::pending("linked mirror had no export before the main-eye capture")
        } else if reflection.awaiting_mirror {
            Availability::pending("mirror source residency or target is preparing")
        } else if reflection.planar_configured {
            Availability::new(Status::Disabled, Some("no active linked mirror for this camera"))
        } else {
            Availability::new(Status::Disabled, Some("planar reflection is disabled for this profile"))
        }
    }

    fn mesh(&self, draw: SubmittedMesh) -> Mesh {
        let source = self.tiers.get(&draw.source);
        let emitted = self.tiers.get(&draw.emitted);
        let level = match draw.owner {
            "compact_generated" | "paired_cards" => None,
            _ => draw.lod.or_else(|| emitted.map(|tier| tier.level)),
        };
        let regional = (draw.owner == "regional_lease_parent"
            && draw.ownership == GeometryOwnership::ProxyStorage
            && draw.rows.end - draw.rows.start == 1)
            .then(|| {
                self.regional.get(&(
                    draw.entity.id(),
                    draw.emitted,
                    draw.generation?,
                    draw.index_count,
                ))
            })
            .flatten();
        let group_bounds = draw.group_bounds.or_else(|| {
            regional.map(|regional| {
                let [min, max] = regional.bounds.map(bevy::prelude::Vec3::from_array);
                [
                    ((min + max) * 0.5).to_array(),
                    ((max - min) * 0.5).to_array(),
                ]
            })
        });
        Mesh {
            entity: draw.entity.id().to_bits(),
            ownership: draw.ownership,
            source: handle_text(draw.source),
            emitted: handle_text(draw.emitted),
            authored_source: source.cloned(),
            authored_emitted: emitted.cloned(),
            owner: draw.owner,
            level,
            generation: draw.generation,
            rows: draw.rows,
            group_bounds,
            bounds_issue: group_bounds.is_none().then(|| draw.rigid_bounds_issue.map_or("group_bounds_unreported", |issue| issue.code())),
            regional_extent_meters: regional.map(|regional| regional.width),
            index_count: draw.index_count,
            vertex_count: draw.vertex_count,
        }
    }
}

#[derive(serde::Serialize)]
struct Mesh {
    entity: u64,
    #[serde(serialize_with = "serialize_ownership")]
    ownership: GeometryOwnership,
    source: String,
    emitted: String,
    authored_source: Option<Tier>,
    authored_emitted: Option<Tier>,
    owner: &'static str,
    level: Option<usize>,
    generation: Option<u64>,
    rows: Range<u32>,
    group_bounds: Option<[[f32; 3]; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bounds_issue: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    regional_extent_meters: Option<u32>,
    index_count: u32,
    vertex_count: u32,
}

fn serialize_ownership<S: serde::Serializer>(
    ownership: &GeometryOwnership,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(ownership.code())
}

impl Mesh {
    fn comparable_model(&self) -> Option<(GeometryOwnership, u64, &str)> {
        matches!(
            self.ownership,
            GeometryOwnership::Individual | GeometryOwnership::StaticModel
        )
        .then_some((self.ownership, self.entity, self.source.as_str()))
    }

    fn terrain_binding(&self) -> Option<(u64, &str)> {
        (self.ownership == GeometryOwnership::Individual)
            .then_some((self.entity, self.emitted.as_str()))
    }

    fn replacement(&self) -> bool {
        self.source != self.emitted
            || self.owner.starts_with("regional_")
            || matches!(
                self.owner,
                "paired_cards" | "compact_generated" | "forest_shadow_queue" | "forest_shadow_cut"
            )
    }

    fn indices(&self) -> u64 {
        u64::from(self.index_count) * u64::from(self.rows.end - self.rows.start)
    }

    fn name(&self) -> &str {
        self.authored_source.as_ref().map_or_else(
            || {
                self.authored_emitted
                    .as_ref()
                    .map_or(self.owner, |tier| &tier.asset)
            },
            |tier| &tier.asset,
        )
    }

    fn line(&self) -> String {
        let mut tier = self.level.map_or_else(
            || self.owner.to_owned(),
            |tier| format!("LOD {tier} · {}", self.owner),
        );
        if let Some(generation) = self.generation {
            tier.push_str(&format!(" · generation {generation}"));
        }
        let source = self.authored_source.as_ref().map_or_else(
            || self.source.clone(),
            |tier| format!("LOD {} / {}", tier.level, self.source),
        );
        format!(
            "{} · {} {} · {} → {} / {} · {} rows · {} indices each",
            self.name(),
            match self.ownership {
                GeometryOwnership::Individual => "entity",
                GeometryOwnership::StaticModel => "model group",
                GeometryOwnership::ProxyStorage => "proxy storage",
                GeometryOwnership::BatchRepresentative => "batch representative",
            },
            self.entity,
            source,
            tier,
            self.emitted,
            self.rows.end - self.rows.start,
            self.index_count,
        )
    }
}

#[derive(serde::Serialize)]
struct Pass {
    consumer: &'static str,
    render_view: u64,
    owner: u64,
    viewing_camera: u64,
    pass: &'static str,
    cascade: Option<u32>,
    atlas_layer: Option<u32>,
    atlas: Option<String>,
    #[serde(skip)]
    directional: Option<DirectionalGeometrySource>,
    state: &'static str,
    source_render_frame: Option<u32>,
    depth_seed_generation: Option<u64>,
    depth_seed_groups: Option<usize>,
    tracked_commands: Option<Commands>,
    raw_pass_accesses: u64,
    unreceipted_direct_references: bool,
    cpu_packed_commands: u64,
    unsupported_stock_indirect_calls: u64,
    counted_runs: Vec<CountedRun>,
    draws: Vec<Mesh>,
    proxies: Vec<Proxy>,
}

impl Pass {
    fn shadow_key(&self) -> Option<ShadowKey> {
        Some(ShadowKey { light: self.owner, cascade: self.cascade?, layer: self.atlas_layer? })
    }
}

#[derive(serde::Serialize)]
struct Proxy {
    owner: &'static str,
    fingerprint: String,
    indices: u32,
    covered_sources: Option<usize>,
}

#[derive(Default, serde::Serialize)]
struct Commands {
    draws_or_indirect_calls: u64,
    direct_draws: u64,
    direct_index_references: u64,
    direct_vertex_references: u64,
}

#[derive(Default, serde::Serialize)]
pub(super) struct GroupMapCoverage {
    commands: Commands,
    observed_passes: usize,
    census_unavailable_passes: usize,
    raw_pass_accesses: u64,
    unreceipted_direct_passes: usize,
    generic_indirect_calls: u64,
    counted_runs_without_full_receipts: usize,
    reported_groups: usize,
    projected_groups: usize,
    omitted_groups: BTreeMap<&'static str, usize>,
    seed_groups: Option<usize>,
}

impl GroupMapCoverage {
    fn observe_pass(&mut self, pass: &Pass) {
        self.observed_passes += 1;
        if let Some(commands) = &pass.tracked_commands {
            self.commands.draws_or_indirect_calls += commands.draws_or_indirect_calls;
            self.commands.direct_draws += commands.direct_draws;
            self.commands.direct_index_references += commands.direct_index_references;
            self.commands.direct_vertex_references += commands.direct_vertex_references;
        } else {
            self.census_unavailable_passes += 1;
        }
        self.raw_pass_accesses += pass.raw_pass_accesses;
        self.unreceipted_direct_passes += usize::from(pass.unreceipted_direct_references);
        self.generic_indirect_calls += pass.unsupported_stock_indirect_calls;
        self.counted_runs_without_full_receipts += pass.counted_runs.iter().filter(|run| run.status != "mapped").count();
        self.seed_groups = self.seed_groups.or(pass.depth_seed_groups);
        // Proxy storage has an issued product receipt without a Mesh footprint.
        self.reported_groups += pass.proxies.len();
        if !pass.proxies.is_empty() {
            *self.omitted_groups.entry("proxy_bounds_unreported").or_default() += pass.proxies.len();
        }
    }

    fn observe_group(&mut self, result: Result<Projection, &'static str>) {
        self.reported_groups += 1;
        let reason = match result {
            Ok(Projection::Mapped) => {
                self.projected_groups += 1;
                return;
            }
            Ok(Projection::Tiny) => "below_four_pixels",
            Ok(Projection::NoVisibleEdges) => "no_visible_box_edge",
            Ok(Projection::InvalidBounds) => "invalid_bounds",
            Err(reason) => reason,
        };
        *self.omitted_groups.entry(reason).or_default() += 1;
    }

    pub(super) fn status(&self) -> &'static str {
        if self.projected_groups != 0 {
            "mapped_groups"
        } else if self.commands.draws_or_indirect_calls != 0 || self.reported_groups != 0 {
            "issued_without_mapped_groups"
        } else if self.observed_passes == 0 || self.census_unavailable_passes != 0 || self.raw_pass_accesses != 0 {
            "issuance_unverified"
        } else {
            "no_observed_calls"
        }
    }

    pub(super) fn lines(&self) -> Vec<String> {
        let state = match self.status() {
            "mapped_groups" => "Mapped group bounds",
            "issued_without_mapped_groups" => "Calls issued · no mappable bounds",
            "issuance_unverified" if self.observed_passes == 0 => "No matching pass receipt",
            "issuance_unverified" => "Draw issuance could not be verified",
            _ => "No draw calls in the observed passes",
        };
        let mut lines = vec![
            state.into(),
            format!(
                "{} of {} reported groups mapped · {} tracked draw/indirect calls",
                self.projected_groups, self.reported_groups, self.commands.draws_or_indirect_calls,
            ),
        ];
        if !self.omitted_groups.is_empty() {
            let reasons = self.omitted_groups.iter().map(|(&reason, count)| {
                let label = match reason {
                    "below_four_pixels" => "too small",
                    "no_visible_box_edge" => "no visible box edge",
                    "invalid_bounds" => "invalid bounds",
                    "instance_rows_unproved" => "instance rows unverified",
                    "vertex_pipeline_unproved" => "unsupported vertex pipeline",
                    "position_upload_unverified" => "unverified uploaded bounds",
                    "instance_transform_unavailable" => "instance transform unavailable",
                    "proxy_bounds_unreported" => "proxy bounds unavailable",
                    _ => "group bounds unavailable",
                };
                format!("{count} {label}")
            }).collect::<Vec<_>>().join(" · ");
            lines.push(reasons);
        }
        if self.generic_indirect_calls != 0 || self.counted_runs_without_full_receipts != 0 {
            lines.push(format!(
                "{} generic indirect calls · {} counted runs lack complete receipts",
                self.generic_indirect_calls, self.counted_runs_without_full_receipts,
            ));
        }
        if self.unreceipted_direct_passes != 0 || self.raw_pass_accesses != 0 || self.census_unavailable_passes != 0 {
            lines.push(format!(
                "{} passes with extra direct references · {} raw pass accesses · {} passes without census",
                self.unreceipted_direct_passes, self.raw_pass_accesses, self.census_unavailable_passes,
            ));
        }
        if let Some(groups) = self.seed_groups {
            lines.push(format!("{groups} seed groups · current residual bounds only"));
        }
        lines
    }
}

#[derive(serde::Serialize)]
struct CountedRun {
    status: &'static str,
    offered_commands: u32,
    gpu_commands: Option<u32>,
    gpu_rows: Option<u64>,
    gpu_index_references: Option<u64>,
    unmatched_commands: u32,
}

#[derive(serde::Serialize)]
struct TerrainSubmission {
    page: usize,
    pass: &'static str,
    index_references: u64,
}

#[derive(serde::Serialize)]
struct TerrainPageEvidence {
    class: Class,
    pending_fine_jobs: Vec<usize>,
}

fn terrain_evidence(terrain: &Snapshot, submissions: &[TerrainSubmission]) -> Vec<TerrainPageEvidence> {
    let mut successors = HashMap::<_, Vec<usize>>::new();
    for (index, job) in terrain.pending_pages.iter().enumerate() {
        if let Some(key) = job.refinement_key() {
            successors.entry(key).or_default().push(index);
        }
    }
    terrain.pages.iter().enumerate().map(|(page, allocation)| {
        let submitted = submissions.binary_search_by_key(&page, |draw| draw.page).is_ok();
        let pending_fine_jobs = successors.get(&(allocation.address.coord, allocation.generation))
            .into_iter().flatten().copied()
            .filter(|&index| terrain.pending_pages[index].refines(allocation))
            .collect::<Vec<_>>();
        let class = if allocation.entity.is_none() {
            Class::Unbound
        } else {
            terrain_class(allocation.address.kind, submitted, !pending_fine_jobs.is_empty())
        };
        TerrainPageEvidence { class, pending_fine_jobs }
    }).collect()
}

#[derive(serde::Serialize)]
pub(super) struct Disagreement {
    light: u64,
    cascade: u32,
    atlas_layer: u32,
    render_view: u64,
    atlas_id: Option<u32>,
    distinct_sources: usize,
    entity: u64,
    source_mesh: String,
    asset: String,
    main_mesh: String,
    shadow_mesh: String,
    main_level: Option<usize>,
    shadow_level: Option<usize>,
    main_indices_per_row: u32,
    shadow_indices_per_row: u32,
    bounds: Option<[[f32; 3]; 2]>,
    main_bounds: Option<[[f32; 3]; 2]>,
}

impl Disagreement {
    fn key(&self) -> ShadowKey {
        ShadowKey { light: self.light, cascade: self.cascade, layer: self.atlas_layer }
    }

    pub(super) fn lines(&self) -> [String; 2] {
        let tier = |level: Option<usize>| level.map_or_else(|| "tier unknown".into(), |level| format!("LOD {level}"));
        [
            format!("{} same-source mesh choices differ · model {} · source {}", self.distinct_sources, self.entity, self.source_mesh),
            format!("Main {} · {} · {} indices  /  Caster {} · {} · {} indices",
                self.main_mesh, tier(self.main_level), self.main_indices_per_row,
                self.shadow_mesh, tier(self.shadow_level), self.shadow_indices_per_row),
        ]
    }
}

#[derive(Default, serde::Serialize)]
struct CountedReadback {
    staging_maps: usize,
    buffer_copies: usize,
    bytes: u64,
}

#[derive(PartialEq)]
pub(super) struct GroupKey {
    source: String,
    bounds: [[f32; 3]; 2],
}

#[derive(serde::Serialize)]
pub(super) struct Report {
    frame: u32,
    coverage: [&'static str; 4],
    passes: Vec<Pass>,
    reflection: Reflection,
    terrain: Option<Snapshot>,
    terrain_submissions: Vec<TerrainSubmission>,
    terrain_page_evidence: Vec<TerrainPageEvidence>,
    main_group_coverage: Option<GroupMapCoverage>,
    shadow_group_coverage: Option<GroupMapCoverage>,
    main_shadow_disagreements: Vec<Disagreement>,
    counted_readback: CountedReadback,
    #[serde(skip)]
    maps: [Option<Map>; 2],
    shadow_witness_map: Option<Map>,
    #[serde(skip)]
    shadow_group_map: Option<Map>,
    #[serde(skip_serializing_if = "Option::is_none")]
    main_shadow_witness: Option<Map>,
    #[serde(skip)]
    summaries: [Vec<String>; 4],
}

impl Report {
    pub(super) fn shadow_witness(&self, receipt: Receipt) -> Option<&Disagreement> {
        let Receipt::CasterDepth { key, view, atlas_id, state, .. } = receipt else { return None };
        if !state.has_current_rows() {
            return None;
        }
        self.main_shadow_disagreements.iter().find(|row| {
            row.key() == key && row.render_view == view && row.atlas_id == Some(atlas_id)
        })
    }

    pub(super) fn prepare_shadow_witness(
        &mut self,
        receipt: Receipt,
        main_camera: Option<&CameraAtFrame>,
    ) {
        let Receipt::CasterDepth { clip_from_world, size, .. } = receipt else { return };
        let Some(witness) = self.shadow_witness(receipt) else { return };
        let main = main_camera
            .and_then(|camera| witness.main_bounds.map(|bounds| (camera, bounds)))
            .and_then(|(camera, bounds)| comparison_map(&spatial::Projector::new(camera), bounds));
        self.shadow_witness_map = witness.bounds.and_then(|bounds| {
            comparison_map(&spatial::Projector::from_clip(clip_from_world, size), bounds)
        });
        self.main_shadow_witness = main;
    }

    pub(super) fn prepare_shadow_groups(&mut self, receipt: Receipt, eye: u64) {
        let Receipt::CasterDepth { key, atlas_id, view, size, clip_from_world, state } = receipt else { return };
        if !state.has_current_rows() {
            return;
        }
        let started = Instant::now();
        let projector = spatial::Projector::from_clip(clip_from_world, size);
        let mut map = Map::default();
        let mut coverage = GroupMapCoverage::default();
        for (index, pass) in self.passes.iter().enumerate().filter(|(_, pass)| {
            pass.render_view == view && pass.viewing_camera == eye
                && pass.shadow_key() == Some(key) && pass.source_render_frame == Some(self.frame)
                && matches!(pass.state, "raster" | "seed_and_residual_raster")
                && pass.directional.is_some_and(|source| {
                    u32::from(std::num::NonZeroU32::from(source.atlas)) == atlas_id
                        && source.clip_from_world == clip_from_world
                })
        }) {
            add_group_bounds(&mut map, &mut coverage, &projector, index, pass, |_| Class::CasterGroup);
        }
        map.projection_cpu_us = started.elapsed().as_micros();
        self.shadow_group_coverage = Some(coverage);
        self.shadow_group_map = Some(map);
    }

    pub(super) fn group_coverage(&self, mode: Mode) -> Option<&GroupMapCoverage> {
        match mode {
            Mode::MainLod => self.main_group_coverage.as_ref(),
            Mode::ShadowLod => self.shadow_group_coverage.as_ref(),
            _ => None,
        }
    }

    pub(super) fn shadow_witness_map(&self) -> Option<&Map> {
        self.shadow_witness_map.as_ref()
    }

    pub(super) fn main_shadow_witness(&self) -> Option<&Map> {
        self.main_shadow_witness.as_ref()
    }

    pub(super) fn map(&self, mode: Mode) -> Option<&Map> {
        if mode == Mode::ShadowLod {
            return self.shadow_group_map.as_ref();
        }
        self.maps[Self::map_index(mode)?].as_ref()
    }

    fn map_index(mode: Mode) -> Option<usize> {
        match mode {
            Mode::MainLod => Some(0),
            Mode::TerrainResidency => Some(1),
            _ => None,
        }
    }

    pub(super) fn prepare_map(&mut self, camera: &CameraAtFrame, mode: Mode) {
        let Some(index) = Self::map_index(mode) else {
            return;
        };
        let started = Instant::now();
        let projector = spatial::Projector::new(camera);
        let mut map = Map::default();
        match mode {
            Mode::MainLod => {
                let mut coverage = GroupMapCoverage::default();
                for (index, pass) in self.passes.iter().enumerate().filter(|(_, pass)| {
                    pass.consumer == "main"
                        && pass.viewing_camera == camera.entity
                        && pass.source_render_frame.is_none_or(|frame| frame == self.frame)
                }) {
                    add_group_bounds(&mut map, &mut coverage, &projector, index, pass, |mesh| {
                        mesh.regional_extent_meters.map_or_else(|| Class::lod(mesh.level), Class::hlod)
                    });
                }
                self.summaries[0].splice(0..0, coverage.lines());
                self.main_group_coverage = Some(coverage);
            }
            Mode::TerrainResidency => {
                if let Some(terrain) = &self.terrain {
                    // Draw reusable bounds first, so thin submitted borders
                    // remain legible when both allocations cover the same page.
                    for (page, allocation) in terrain
                        .pages
                        .iter()
                        .enumerate()
                        .filter(|(_, page)| page.entity.is_none())
                    {
                        map.add(
                            &projector,
                            Location::Page { page },
                            Class::Unbound,
                            allocation.world_bounds,
                        );
                    }
                    for (page, allocation) in terrain
                        .pages
                        .iter()
                        .enumerate()
                        .filter(|(_, page)| page.entity.is_some())
                    {
                        let class = self.terrain_page_evidence[page].class;
                        map.add(
                            &projector,
                            Location::Page { page },
                            class,
                            allocation.world_bounds,
                        );
                    }
                }
            }
            _ => unreachable!("spatial map mode"),
        }
        map.projection_cpu_us = started.elapsed().as_micros();
        self.maps[index] = Some(map);
    }

    pub(super) fn mark_label(&self, mark: Mark) -> Option<String> {
        match mark.location {
            Location::ShadowWitness => None,
            Location::Group { pass, draw } => {
                let mesh = self.passes.get(pass)?.draws.get(draw)?;
                let references = if mesh.index_count == 0 {
                    "vertices"
                } else {
                    "indices"
                };
                Some(format!(
                    "{} · group context · {} {references} per row · {} rows",
                    mark.class.style().label,
                    mesh.index_count.max(mesh.vertex_count),
                    mesh.rows.end - mesh.rows.start
                ))
            }
            Location::Page { page } => {
                let allocation = self.terrain.as_ref()?.pages.get(page)?;
                let [x, z] = allocation.address.coord;
                let overview = allocation
                    .address
                    .level
                    .map_or_else(String::new, |level| format!(" · quadtree level {level}"));
                let pending = self.terrain_pending_label(page);
                Some(format!(
                    "{x}, {z}{overview} · {} · generation {}{pending}",
                    mark.class.style().label,
                    allocation.generation
                ))
            }
        }
    }

    pub(super) fn log_pinned_mark(&self, mark: Mark, request: u64) {
        let Location::Group { pass, draw } = mark.location else { return };
        let pass = &self.passes[pass];
        let mesh = &pass.draws[draw];
        bevy::log::debug!(request, render_frame = self.frame, render_view = pass.render_view,
            camera = pass.viewing_camera, asset = mesh.name(), source = %mesh.source, emitted = %mesh.emitted,
            group_bounds = ?mesh.group_bounds, level = ?mesh.level,
            indices_per_row = mesh.index_count, rows = ?mesh.rows, "pinned spatial group receipt");
    }

    pub(super) fn group_key(&self, mark: Mark) -> Option<GroupKey> {
        let Location::Group { pass, draw } = mark.location else {
            return None;
        };
        let mesh = self.passes.get(pass)?.draws.get(draw)?;
        Some(GroupKey {
            source: mesh
                .authored_source
                .as_ref()
                .map_or_else(|| mesh.source.clone(), |tier| tier.asset.clone()),
            bounds: mesh.group_bounds?,
        })
    }

    pub(super) fn pinned_mark(&self, key: &GroupKey) -> Option<Mark> {
        let mut matches = self
            .map(Mode::MainLod)?
            .marks
            .iter()
            .copied()
            .filter(|mark| {
                let Location::Group { pass, draw } = mark.location else {
                    return false;
                };
                let mesh = &self.passes[pass].draws[draw];
                mesh.group_bounds == Some(key.bounds)
                    && mesh
                        .authored_source
                        .as_ref()
                        .map_or(mesh.source.as_str(), |tier| tier.asset.as_str())
                        == key.source
            });
        let mark = matches.next()?;
        matches.next().is_none().then_some(mark)
    }

    pub(super) fn availability(&self, mode: Mode) -> Availability {
        let has_pass = self.passes.iter().any(|pass| matches_mode(pass, mode));
        match mode {
            Mode::MainLod if !has_pass => {
                Availability::pending("main opaque geometry pass unavailable")
            }
            Mode::TerrainResidency
                if self
                    .terrain
                    .as_ref()
                    .is_some_and(|terrain| terrain.device_recovering) =>
            {
                Availability::pending("terrain residency is recovering on this device")
            }
            Mode::TerrainResidency
                if self
                    .terrain
                    .as_ref()
                    .is_none_or(|terrain| !terrain.room_exists) =>
            {
                Availability::new(
                    Status::Disabled,
                    Some("this room has no terrain page stream"),
                )
            }
            _ => Availability::READY,
        }
    }

    pub(super) fn source_frame(&self, mode: Mode) -> Option<u32> {
        if self.availability(mode).status != Status::Ready {
            return None;
        }
        self.passes
            .iter()
            .filter(|pass| matches_mode(pass, mode))
            .any(|pass| pass.source_render_frame == Some(self.frame))
            .then_some(self.frame)
    }

    pub(super) fn lines(&self, mode: Mode) -> &[String] {
        Mode::WORLD
            .iter()
            .position(|&world| world == mode)
            .map_or(&[], |index| &self.summaries[index])
    }

    fn summarize(&self, mode: Mode) -> Vec<String> {
        match mode {
            Mode::TerrainResidency => {
                let Some(terrain) = &self.terrain else {
                    return Vec::new();
                };
                let counts = ["coarse", "fine", "overview"].map(|kind| {
                    terrain
                        .pages
                        .iter()
                        .filter(|page| page.address.kind == kind)
                        .count()
                });
                let bound = terrain
                    .pages
                    .iter()
                    .filter(|page| page.entity.is_some())
                    .count();
                let submitted_pages: BTreeSet<_> = self
                    .terrain_submissions
                    .iter()
                    .map(|draw| draw.page)
                    .collect();
                let indices: u64 = self
                    .terrain_submissions
                    .iter()
                    .map(|draw| draw.index_references)
                    .sum();
                let mut lines = vec![
                    format!(
                        "{} coarse · {} fine · {} overview allocations",
                        counts[0], counts[1], counts[2]
                    ),
                    format!(
                        "{bound} bound · {} unbound · {} submitted to main eye",
                        terrain.pages.len() - bound,
                        submitted_pages.len()
                    ),
                    format!(
                        "{indices} submitted index references · {} pending near jobs",
                        terrain.pending_pages.len()
                    ),
                ];
                if let Some(page) = submitted_pages.first().and_then(|i| terrain.pages.get(*i)) {
                    lines.push(format!(
                        "{} {:?} · generation {} · mesh {}",
                        page.address.kind, page.address.coord, page.generation, page.mesh
                    ));
                }
                lines
            }
            Mode::MainLod | Mode::ShadowLod | Mode::ReflectionLod => {
                let mut lines = Vec::new();
                if mode == Mode::ShadowLod {
                    if let Some(example) = self.main_shadow_disagreements.first() {
                        lines.push(format!(
                            "C{} · {} matching sources submit different mesh handles",
                            example.cascade, example.distinct_sources
                        ));
                        lines.push(format!(
                            "  Entity {} · main {} · shadow {}",
                            example.entity, example.main_mesh, example.shadow_mesh
                        ));
                    }
                }
                if mode == Mode::ReflectionLod {
                    let reflection = &self.reflection;
                    if let Some(screen) = &reflection.screen_export
                        && screen.issued && screen.bound_by_eye
                    {
                        lines.push(format!("Water SSR donor is the main-eye opaque export from frame {}", screen.capture_frame));
                    }
                    if let Some(export) = &reflection.export {
                        lines.push(format!(
                            "Mirror {} · link generation {} · {}",
                            export.camera,
                            export.generation,
                            if export.bound_by_eye {
                                "bound"
                            } else {
                                "unbound"
                            }
                        ));
                    }
                }
                for pass in self.passes.iter().filter(|pass| matches_mode(pass, mode)) {
                    let label = match (pass.cascade, pass.atlas_layer) {
                        (Some(cascade), Some(layer)) => format!("C{cascade} · layer {layer}"),
                        _ => pass.pass.to_owned(),
                    };
                    if matches!(pass.state, "retained" | "restored") {
                        lines.push(format!(
                            "{label} · {} from frame {}",
                            pass.state,
                            pass.source_render_frame.unwrap_or_default()
                        ));
                        continue;
                    }
                    let groups = pass.draws.len();
                    let replacements = pass.draws.iter().filter(|draw| draw.replacement()).count();
                    let indices = pass.draws.iter().map(Mesh::indices).sum::<u64>()
                        + pass
                            .proxies
                            .iter()
                            .map(|proxy| u64::from(proxy.indices))
                            .sum::<u64>();
                    if !pass.proxies.is_empty() {
                        lines.push(format!("{label} · {} canopy products", pass.proxies.len()));
                    }
                    if groups != 0 || mode == Mode::ShadowLod {
                        lines.push(format!("{label} · {groups} groups · {replacements} replacements · {indices} indices"));
                    }
                    if let Some(witness) = pass.draws.iter().find(|draw| draw.replacement()) {
                        lines.push(format!("  {}", witness.line()));
                    }
                    if pass.unsupported_stock_indirect_calls > 0
                        || pass.counted_runs.iter().any(|run| run.status != "mapped")
                    {
                        lines.push("  Some indirect geometry has no exact receipt".into());
                    }
                }
                lines
            }
            _ => Vec::new(),
        }
    }

    fn detail_passes(&self, mode: Mode, shadow: Option<ShadowKey>) -> impl Iterator<Item = &Pass> {
        self.passes.iter().filter(move |pass| {
            matches_mode(pass, mode) && shadow.is_none_or(|key| pass.shadow_key() == Some(key))
        })
    }

    fn terrain_pending_label(&self, page: usize) -> String {
        self.terrain.as_ref().and_then(|terrain| {
            let &index = self.terrain_page_evidence.get(page)?.pending_fine_jobs.first()?;
            terrain.pending_pages.get(index)
        }).map_or_else(String::new, |job| format!(" · {}", job.refinement_label()))
    }

    pub(super) fn detail_count(&self, mode: Mode, shadow: Option<ShadowKey>) -> usize {
        if mode == Mode::TerrainResidency {
            return self
                .terrain
                .as_ref()
                .map_or(0, |terrain| terrain.pages.len());
        }
        self.detail_passes(mode, shadow)
            .map(|pass| pass.draws.len() + pass.proxies.len())
            .sum()
    }

    pub(super) fn detail_row(
        &self,
        mode: Mode,
        shadow: Option<ShadowKey>,
        mut i: usize,
    ) -> Option<String> {
        if mode == Mode::TerrainResidency {
            let page = self.terrain.as_ref()?.pages.get(i)?;
            let submitted = self
                .terrain_submissions
                .binary_search_by_key(&i, |draw| draw.page)
                .is_ok();
            let [x, z] = page.address.coord;
            let name = page.address.level.map_or_else(
                || page.address.kind.to_owned(),
                |level| format!("overview L{level}"),
            );
            return Some(format!(
                "{name} ({x}, {z}) · generation {} · {} · mesh {} · {}{}",
                page.generation,
                page.state,
                page.mesh,
                if submitted { "submitted" } else { "no observed draw" },
                self.terrain_pending_label(i),
            ));
        }
        for pass in self.detail_passes(mode, shadow) {
            if let Some(draw) = pass.draws.get(i) {
                let name = pass
                    .cascade
                    .map_or(pass.pass.to_owned(), |cascade| format!("C{cascade}"));
                return Some(format!("{name}   {}", draw.line()));
            }
            i -= pass.draws.len();
            if let Some(proxy) = pass.proxies.get(i) {
                return Some(format!(
                    "C{} · {} · {} indices · {}",
                    pass.cascade.unwrap_or_default(),
                    proxy.owner,
                    proxy.indices,
                    proxy.fingerprint
                ));
            }
            i -= pass.proxies.len();
        }
        None
    }

    pub(super) fn shadow_choices(&self) -> BTreeSet<ShadowKey> {
        self.passes.iter().filter_map(Pass::shadow_key).collect()
    }
}

fn add_group_bounds(
    map: &mut Map,
    coverage: &mut GroupMapCoverage,
    projector: &spatial::Projector,
    index: usize,
    pass: &Pass,
    classify: impl Fn(&Mesh) -> Class,
) {
    coverage.observe_pass(pass);
    for (draw, mesh) in pass.draws.iter().enumerate() {
        let result = if let Some([center, half]) = mesh.group_bounds {
            let center = bevy::prelude::Vec3::from_array(center);
            let half = bevy::prelude::Vec3::from_array(half);
            Ok(map.add(projector, Location::Group { pass: index, draw }, classify(mesh),
                [(center - half).to_array(), (center + half).to_array()]))
        } else {
            Err(mesh.bounds_issue.unwrap_or("group_bounds_unreported"))
        };
        coverage.observe_group(result);
    }
}

fn comparison_map(projector: &spatial::Projector, [center, half]: [[f32; 3]; 2]) -> Option<Map> {
    let center = bevy::prelude::Vec3::from_array(center);
    let half = bevy::prelude::Vec3::from_array(half);
    let mut map = Map::default();
    map.add(
        projector,
        Location::ShadowWitness,
        Class::CasterComparison,
        [(center - half).to_array(), (center + half).to_array()],
    );
    (!map.marks.is_empty()).then_some(map)
}

fn terrain_class(kind: &str, submitted: bool, fine_pending: bool) -> Class {
    match (kind, submitted, fine_pending) {
        ("coarse", true, true) => Class::FinePending,
        ("coarse", true, false) => Class::TerrainCoarse,
        ("fine", true, _) => Class::TerrainFine,
        ("overview", true, _) => Class::TerrainOverview,
        _ => Class::BoundUnconfirmed,
    }
}

fn matches_mode(pass: &Pass, mode: Mode) -> bool {
    match mode {
        Mode::MainLod | Mode::TerrainResidency => pass.consumer == "main",
        Mode::ShadowLod => pass.consumer == "directional",
        Mode::ReflectionLod => pass.consumer == "planar",
        _ => false,
    }
}

// One auxiliary mapping for the admitted ranges. The maximum is diagnostic
// readback memory, unrelated to the render scene's device or streaming limits.
const MAX_COUNTED_COPY: u64 = 16 * 1024 * 1024;
const ARG_WORDS: usize = 5;
type Mapping = Arc<Mutex<Option<Result<Vec<u32>, ()>>>>;

pub(super) struct Pending {
    inputs: Inputs,
    frame: u32,
    passes: Vec<GeometryPassReceipt>,
    counted: Vec<RunCopy>,
    map: Option<Mapping>,
    completion: Arc<AtomicBool>,
    counted_readback: CountedReadback,
}

struct RunCopy {
    pass: usize,
    offset: Option<usize>,
    run: CountedGeometry,
}

impl Pending {
    pub(super) fn begin(
        inputs: Inputs,
        mut passes: Vec<GeometryPassReceipt>,
        reflection: ReflectionGeometry,
        eye: bevy::prelude::Entity,
        frame: u32,
        ctx: &mut RenderContext,
    ) -> Self {
        let mut inputs = inputs;
        let to_export = |export: &ReflectionExportReceipt, planar: bool| Export {
            render_view: export.view.to_bits(),
            camera: export.camera.id().to_bits(),
            generation: export.generation,
            capture_frame: frame,
            source_render_frame: export.source_render_frame,
            issued: export.drew,
            bound_by_eye: export.reciprocal && reflection.is_bound(eye, export, planar),
            history_reprojected: export.history_candidate_render_frame.is_some(),
            history_candidate_render_frame: export.history_candidate_render_frame,
            source_viewport: export.viewport,
            world_from_view: export.world_from_view,
            clip_from_view: export.clip_from_view,
        };
        inputs.reflection.export = reflection.planar.as_ref().filter(|export| {
            inputs.reflection.linked_mirror == Some(export.camera.id().to_bits())
                && inputs.reflection.linked_revision == Some(export.generation)
        }).map(|export| to_export(export, true));
        inputs.reflection.screen_export = reflection.screen.as_ref()
            .filter(|export| export.view == eye)
            .map(|export| to_export(export, false));
        let mut bytes = 0;
        let mut counted = Vec::new();
        let limit = MAX_COUNTED_COPY.min(ctx.render_device().limits().max_buffer_size);
        for (pass, receipt) in passes.iter_mut().enumerate() {
            for run in receipt.counted.drain(..) {
                let size = 4 + u64::from(run.max_commands) * ARG_WORDS as u64 * 4;
                let offset = (bytes + size <= limit).then(|| {
                    let offset = bytes;
                    bytes += size;
                    (offset / 4) as usize
                });
                counted.push(RunCopy { pass, offset, run });
            }
        }
        let counted_readback = CountedReadback {
            bytes,
            staging_maps: usize::from(bytes > 0),
            buffer_copies: counted.iter().filter(|copy| copy.offset.is_some()).count() * 2,
        };
        bevy::log::debug!(
            render_frame = frame,
            staging_maps = counted_readback.staging_maps,
            buffer_copies = counted_readback.buffer_copies,
            bytes,
            "open-world counted geometry observation"
        );
        let map = if bytes > 0 {
            let buffer = ctx.render_device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("open-world counted geometry readback"),
                size: bytes,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let diagnostics = ctx.diagnostic_recorder();
            let encoder = ctx.command_encoder();
            let diagnostics = diagnostics.as_deref();
            let span = diagnostics.time_span(encoder, "render_debug_counted_arguments");
            for copy in &counted {
                let Some(offset) = copy.offset.map(|offset| offset as u64 * 4) else {
                    continue;
                };
                encoder.copy_buffer_to_buffer(&copy.run.count, 0, &buffer, offset, Some(4));
                encoder.copy_buffer_to_buffer(
                    &copy.run.args,
                    0,
                    &buffer,
                    offset + 4,
                    Some(u64::from(copy.run.max_commands) * ARG_WORDS as u64 * 4),
                );
            }
            span.end(encoder);
            let map = Arc::new(Mutex::new(None));
            let complete = Arc::clone(&map);
            let back = buffer.clone();
            encoder.map_buffer_on_submit(&buffer, wgpu::MapMode::Read, .., move |result| {
                let words = result.map_err(|_| ()).and_then(|_| {
                    let mapped = back.slice(..).get_mapped_range().map_err(|_| ())?;
                    Ok(mapped
                        .chunks_exact(4)
                        .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
                        .collect())
                });
                if words.is_ok() {
                    back.unmap();
                }
                *complete.lock().unwrap() = Some(words);
            });
            Some(map)
        } else {
            None
        };
        let completion = Arc::new(AtomicBool::new(false));
        let completed = Arc::clone(&completion);
        ctx.command_encoder().on_submitted_work_done(move || {
            completed.store(true, Ordering::Release);
        });
        Self {
            inputs,
            frame,
            passes,
            counted,
            map,
            completion,
            counted_readback,
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.completion.load(Ordering::Acquire)
            && self
                .map
                .as_ref()
                .is_none_or(|state| state.lock().unwrap().is_some())
    }

    pub(super) fn finish(self) -> Report {
        let words = self
            .map
            .and_then(|state| state.lock().unwrap().take())
            .and_then(Result::ok);
        let mut counted = BTreeMap::<usize, Vec<CountedRun>>::new();
        let mut counted_draws = BTreeMap::<usize, Vec<SubmittedMesh>>::new();
        for copy in self.counted {
            let offset = copy.offset;
            let (summary, draws) = resolve_counted(copy.run, offset, words.as_deref());
            counted.entry(copy.pass).or_default().push(summary);
            counted_draws.entry(copy.pass).or_default().extend(draws);
        }
        let mut passes = self
            .passes
            .into_iter()
            .enumerate()
            .map(|(i, pass)| {
                let (state, source_render_frame, seed) = match pass.state {
                    GeometryPassState::Raster => ("raster", Some(self.frame), None),
                    GeometryPassState::ClearOnly => ("clear_only", None, None),
                    GeometryPassState::Retained { source_frame } => {
                        ("retained", Some(source_frame), None)
                    }
                    GeometryPassState::Restored { source_frame } => {
                        ("restored", Some(source_frame), None)
                    }
                    GeometryPassState::RasterWithDepthSeed {
                        generation,
                        covered_groups,
                    } => (
                        "seed_and_residual_raster",
                        Some(self.frame),
                        Some((generation, covered_groups)),
                    ),
                };
                let view = pass.view;
                let retained = view.retained;
                let (consumer, cascade) = match view.consumer {
                    GeometryConsumer::Main => ("main", None),
                    GeometryConsumer::Planar => ("planar", None),
                    GeometryConsumer::Directional => ("directional", Some(retained.subview_index)),
                };
                let unreceipted_direct_references = pass.commands.is_some_and(|[_, _, indices, vertices]| {
                    let references = |elements: u32, rows: &Range<u32>| {
                        u64::from(elements) * u64::from(rows.end - rows.start)
                    };
                    let known_indices = pass.draws.iter().map(|mesh| references(mesh.index_count, &mesh.rows)).sum::<u64>()
                        + pass.proxies.iter().map(|proxy| u64::from(proxy.indices)).sum::<u64>();
                    let known_vertices = pass.draws.iter().map(|mesh| references(mesh.vertex_count, &mesh.rows)).sum::<u64>();
                    indices > known_indices || vertices > known_vertices
                });
                let mut draws: Vec<_> = pass
                    .draws
                    .into_iter()
                    .chain(counted_draws.remove(&i).into_iter().flatten())
                    .map(|draw| self.inputs.mesh(draw))
                    .collect();
                draws.sort_unstable_by_key(|draw| (draw.entity, draw.rows.start, draw.rows.end));
                Pass {
                    consumer,
                    render_view: view.view.to_bits(),
                    pass: view.pass,
                    cascade,
                    state,
                    source_render_frame,
                    viewing_camera: retained
                        .auxiliary_entity
                        .unwrap_or(retained.main_entity)
                        .id()
                        .to_bits(),
                    owner: retained.main_entity.id().to_bits(),
                    atlas_layer: pass.directional.map(|source| source.layer),
                    atlas: pass.directional.map(|source| format!("{:?}", source.atlas)),
                    directional: pass.directional,
                    depth_seed_generation: seed.map(|(generation, _)| generation),
                    depth_seed_groups: seed.map(|(_, groups)| groups),
                    tracked_commands: pass.commands.map(
                        |[
                            draws_or_indirect_calls,
                            direct_draws,
                            direct_index_references,
                            direct_vertex_references,
                        ]| Commands {
                            draws_or_indirect_calls,
                            direct_draws,
                            direct_index_references,
                            direct_vertex_references,
                        },
                    ),
                    raw_pass_accesses: pass.raw_pass_accesses,
                    unreceipted_direct_references,
                    cpu_packed_commands: pass.cpu_packed_commands,
                    unsupported_stock_indirect_calls: pass.unsupported_indirect_calls,
                    counted_runs: counted.remove(&i).unwrap_or_default(),
                    proxies: pass
                        .proxies
                        .into_iter()
                        .map(|proxy| Proxy {
                            owner: proxy.owner,
                            fingerprint: proxy
                                .fingerprint
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect(),
                            indices: proxy.indices,
                            covered_sources: proxy.covered_sources,
                        })
                        .collect(),
                    draws,
                }
            })
            .collect::<Vec<_>>();
        passes.sort_unstable_by_key(|pass| (pass.consumer, pass.cascade, pass.pass, pass.owner));

        let mut terrain_submissions = Vec::new();
        if let Some(terrain) = &self.inputs.terrain {
            let bound: HashMap<_, _> = terrain
                .pages
                .iter()
                .enumerate()
                .filter_map(|(i, page)| Some(((page.entity?, page.mesh.as_str()), i)))
                .collect();
            for pass in passes.iter().filter(|pass| {
                pass.consumer == "main" && pass.source_render_frame == Some(self.frame)
            }) {
                terrain_submissions.extend(pass.draws.iter().filter_map(|draw| {
                    let &page = bound.get(&draw.terrain_binding()?)?;
                    if draw.index_count == 0
                        || draw.index_count != terrain.pages[page].indices_per_draw
                    {
                        return None;
                    }
                    Some(TerrainSubmission {
                        page,
                        pass: pass.pass,
                        index_references: draw.indices(),
                    })
                }));
            }
            terrain_submissions.sort_unstable_by_key(|draw| (draw.page, draw.pass));
        }
        let terrain_page_evidence = self.inputs.terrain.as_ref()
            .map_or_else(Vec::new, |terrain| terrain_evidence(terrain, &terrain_submissions));
        let main_shadow_disagreements = compare_casters(&passes, self.frame);
        let mut report = Report {
            frame: self.frame,
            coverage: [
                "Main and mirror receipts cover observed opaque and G-buffer mesh commands.",
                "Directional receipts describe current raster, proven retained depth, or residual raster after a seed. Point and spot views are outside this channel.",
                "Known draw groups can coalesce into one native command. Generic stock GPU-preprocessed indirect and custom draws can contribute work without a mesh receipt.",
                "Terrain joins individually owned commands by exact entity and mesh binding. A stock batch representative covers a wider command, and proxy storage identifies the replacement itself. A reported main/shadow difference compares emitted mesh handles; equal handles can have different physical index backing.",
            ],
            passes,
            reflection: self.inputs.reflection,
            terrain: self.inputs.terrain,
            terrain_submissions,
            terrain_page_evidence,
            main_group_coverage: None,
            shadow_group_coverage: None,
            main_shadow_disagreements,
            counted_readback: self.counted_readback,
            maps: Default::default(),
            shadow_witness_map: None,
            shadow_group_map: None,
            main_shadow_witness: None,
            summaries: Default::default(),
        };
        report.summaries = Mode::WORLD.map(|mode| report.summarize(mode));
        report
    }
}

fn compare_casters(passes: &[Pass], frame: u32) -> Vec<Disagreement> {
    let mut primary = HashMap::new();
    for draw in passes
        .iter()
        .filter(|pass| pass.consumer == "main" && pass.source_render_frame == Some(frame))
        .flat_map(|pass| &pass.draws)
    {
        let Some(model) = draw.comparable_model() else {
            continue;
        };
        primary
            .entry(model)
            .and_modify(|mesh: &mut Option<&Mesh>| {
                if mesh.is_some_and(|earlier| earlier.emitted != draw.emitted) {
                    *mesh = None;
                } else if mesh.is_some_and(|earlier| earlier.group_bounds.is_none() && draw.group_bounds.is_some()) {
                    *mesh = Some(draw);
                }
            })
            .or_insert(Some(draw));
    }

    passes
        .iter()
        .filter_map(|pass| {
            let key = pass.shadow_key()?;
            if pass.source_render_frame != Some(frame) || matches!(pass.state, "retained" | "restored") {
                return None;
            }
            let mut seen = HashSet::new();
            let mut distinct_sources = 0;
            let (main, draw) = pass.draws.iter().filter_map(|draw| {
                let model = draw.comparable_model()?;
                let main = primary.get(&model).copied().flatten()?;
                (draw.emitted != main.emitted && seen.insert(model)).then_some((main, draw))
            }).inspect(|_| distinct_sources += 1)
                .max_by_key(|(main, draw)| (
                    draw.group_bounds.is_some(),
                    main.group_bounds.is_some(),
                    draw.index_count != main.index_count,
                ))?;
            Some(Disagreement {
                light: key.light,
                cascade: key.cascade,
                atlas_layer: key.layer,
                render_view: pass.render_view,
                atlas_id: pass.directional.map(|source| u32::from(std::num::NonZeroU32::from(source.atlas))),
                distinct_sources,
                entity: draw.entity,
                source_mesh: draw.source.clone(),
                asset: draw.name().into(),
                main_mesh: main.emitted.clone(),
                shadow_mesh: draw.emitted.clone(),
                main_level: main.level,
                shadow_level: draw.level,
                main_indices_per_row: main.index_count,
                shadow_indices_per_row: draw.index_count,
                bounds: draw.group_bounds,
                main_bounds: main.group_bounds,
            })
        })
        .collect()
}

fn resolve_counted(
    run: CountedGeometry,
    offset: Option<usize>,
    words: Option<&[u32]>,
) -> (CountedRun, Vec<SubmittedMesh>) {
    let mut result = CountedRun {
        status: "copy_budget",
        offered_commands: run.max_commands,
        gpu_commands: None,
        gpu_rows: None,
        gpu_index_references: None,
        unmatched_commands: 0,
    };
    let Some(offset) = offset else {
        return (result, Vec::new());
    };
    let Some(words) = words else {
        result.status = "map_failed";
        return (result, Vec::new());
    };
    let Some((&commands, args)) = words.get(offset..).and_then(|words| words.split_first()) else {
        result.status = "invalid_arguments";
        return (result, Vec::new());
    };
    let commands = commands.min(run.max_commands);
    let Some(args) = args.get(..commands as usize * ARG_WORDS) else {
        result.status = "invalid_arguments";
        return (result, Vec::new());
    };
    let (emitted, rows, indices, unmatched) = join_commands(run.jobs, args);
    result.status = if unmatched == 0 {
        "mapped"
    } else {
        "unmatched_arguments"
    };
    result.gpu_commands = Some(commands);
    result.gpu_rows = Some(rows);
    result.gpu_index_references = Some(indices);
    result.unmatched_commands = unmatched;
    (result, emitted)
}

fn join_commands(
    jobs: Vec<CountedGeometryJob>,
    args: &[u32],
) -> (Vec<SubmittedMesh>, u64, u64, u32) {
    // Each job owns a disjoint compacted output interval within this run. The
    // renderer uses its start as first_instance. Verify the geometry arguments
    // as well before attaching the GPU-culled row count to a source entity.
    let mut jobs_by_args = HashMap::new();
    for job in jobs {
        let key = (
            job.draw.rows.start,
            job.first_index,
            job.base_vertex,
            job.draw.index_count,
        );
        jobs_by_args
            .entry(key)
            .and_modify(|previous| *previous = None)
            .or_insert(Some(job));
    }
    let mut emitted = Vec::with_capacity(args.len() / ARG_WORDS);
    let (mut rows, mut indices, mut unmatched) = (0, 0, 0);
    for command in args.chunks_exact(ARG_WORDS) {
        let [count, instances, first, base, row] = <[u32; ARG_WORDS]>::try_from(command).unwrap();
        rows += u64::from(instances);
        indices += u64::from(count) * u64::from(instances);
        let job = jobs_by_args
            .remove(&(row, first, base as i32, count))
            .flatten()
            .filter(|job| (1..=job.draw.rows.end - row).contains(&instances));
        if let Some(mut job) = job {
            job.draw.rows.end = row + instances;
            emitted.push(job.draw);
        } else {
            unmatched += 1;
        }
    }
    (emitted, rows, indices, unmatched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::prelude::{AssetId, Entity};

    fn job(start: u32, end: u32) -> CountedGeometryJob {
        CountedGeometryJob {
            first_index: 84,
            base_vertex: -12,
            draw: SubmittedMesh {
                entity: Entity::PLACEHOLDER.into(),
                ownership: GeometryOwnership::StaticModel,
                source: AssetId::default(),
                emitted: AssetId::default(),
                owner: "static_scene_counted",
                rows: start..end,
                index_count: 600,
                vertex_count: 0,
                generation: None,
                lod: None,
                group_bounds: None,
                rigid_bounds_issue: None,
            },
        }
    }

    fn draw(entity: u64, ownership: GeometryOwnership, source: &str, emitted: &str) -> Mesh {
        Mesh {
            entity,
            ownership,
            source: source.into(),
            emitted: emitted.into(),
            authored_source: None,
            authored_emitted: None,
            owner: "fixture",
            level: None,
            generation: None,
            rows: 0..1,
            group_bounds: None,
            bounds_issue: None,
            regional_extent_meters: None,
            index_count: 600,
            vertex_count: 0,
        }
    }

    fn pass(consumer: &'static str, cascade: Option<u32>, draws: Vec<Mesh>) -> Pass {
        Pass {
            consumer,
            render_view: 10,
            owner: 11,
            viewing_camera: 12,
            pass: "fixture",
            cascade,
            atlas_layer: cascade,
            atlas: None,
            directional: None,
            state: "raster",
            source_render_frame: Some(31),
            depth_seed_generation: None,
            depth_seed_groups: None,
            tracked_commands: None,
            raw_pass_accesses: 0,
            unreceipted_direct_references: false,
            cpu_packed_commands: 0,
            unsupported_stock_indirect_calls: 0,
            counted_runs: Vec::new(),
            draws,
            proxies: Vec::new(),
        }
    }

    #[test]
    fn census_and_spatial_coverage_measure_different_things() {
        assert_eq!(GroupMapCoverage::default().status(), "issuance_unverified");
        let mut pass = pass("main", None, Vec::new());
        pass.tracked_commands = Some(Commands::default());
        let mut coverage = GroupMapCoverage::default();
        coverage.observe_pass(&pass);
        assert_eq!(coverage.status(), "no_observed_calls");

        pass.raw_pass_accesses = 1;
        let mut coverage = GroupMapCoverage::default();
        coverage.observe_pass(&pass);
        assert_eq!(coverage.status(), "issuance_unverified");

        pass.raw_pass_accesses = 0;
        pass.tracked_commands.as_mut().unwrap().draws_or_indirect_calls = 1;
        pass.unsupported_stock_indirect_calls = 1;
        let mut coverage = GroupMapCoverage::default();
        coverage.observe_pass(&pass);
        assert_eq!(coverage.status(), "issued_without_mapped_groups");
        assert_eq!(coverage.commands.direct_draws, 0);
        assert_eq!(coverage.reported_groups, 0);

        coverage.observe_group(Err("vertex_pipeline_unproved"));
        coverage.observe_group(Ok(Projection::Tiny));
        coverage.observe_group(Ok(Projection::NoVisibleEdges));
        coverage.observe_group(Ok(Projection::Mapped));
        assert_eq!(coverage.status(), "mapped_groups");
        assert_eq!(coverage.commands.draws_or_indirect_calls, 1);
        assert_eq!(coverage.reported_groups, 4);
        assert_eq!(coverage.projected_groups, 1);
        assert_eq!(coverage.omitted_groups["vertex_pipeline_unproved"], 1);
        assert_eq!(coverage.omitted_groups["below_four_pixels"], 1);
        assert_eq!(coverage.omitted_groups["no_visible_box_edge"], 1);
    }

    #[test]
    fn only_an_issued_coarse_page_can_show_a_pending_fine_replacement() {
        assert!(terrain_class("coarse", true, true) == Class::FinePending);
        assert!(terrain_class("coarse", false, true) == Class::BoundUnconfirmed);
        assert!(terrain_class("coarse", true, false) == Class::TerrainCoarse);
        assert!(terrain_class("fine", true, false) == Class::TerrainFine);
        assert!(terrain_class("overview", true, false) == Class::TerrainOverview);
    }

    #[test]
    fn only_a_proven_common_model_can_report_a_caster_difference() {
        use GeometryOwnership::{BatchRepresentative, ProxyStorage, StaticModel};
        let carrier = 80;
        let main = pass(
            "main",
            None,
            vec![
                draw(carrier, StaticModel, "stock", "color"),
                draw(31, StaticModel, "stock", "color"),
                draw(90, BatchRepresentative, "stock", "color"),
            ],
        );
        let shadow = pass(
            "directional",
            Some(1),
            vec![
                // A single carrier can submit models from both independent stores.
                draw(200, ProxyStorage, "forest_a", "forest_a"),
                draw(201, ProxyStorage, "forest_b", "forest_b"),
                // Even a proxy store whose ID equals a real source is a different scope.
                draw(carrier, ProxyStorage, "stock", "proxy"),
                draw(carrier, StaticModel, "other_source", "other_shadow"),
                draw(90, BatchRepresentative, "stock", "shadow"),
                draw(31, StaticModel, "stock", "shadow"),
            ],
        );
        let comparisons = compare_casters(&[main, shadow], 31);
        assert_eq!(comparisons.len(), 1);
        assert_eq!(comparisons[0].distinct_sources, 1);
        assert_eq!(comparisons[0].entity, 31);
        assert_eq!(comparisons[0].main_mesh, "color");
        assert_eq!(comparisons[0].shadow_mesh, "shadow");
    }

    #[test]
    fn a_representative_cannot_assign_sibling_rows_to_a_terrain_page() {
        let entity = 8;
        let mut batch = draw(entity, GeometryOwnership::ordinary(2), "terrain", "terrain");
        batch.rows = 7..9;
        let individual = draw(entity, GeometryOwnership::ordinary(1), "terrain", "terrain");
        assert_eq!(batch.terrain_binding(), None);
        assert_eq!(individual.terrain_binding(), Some((8, "terrain")));
    }

    #[test]
    fn counted_receipts_use_compacted_rows_and_reject_mismatched_geometry() {
        let args = [600, 3, 84, -12i32 as u32, 90, 618, 5, 84, -12i32 as u32, 12];
        let (emitted, rows, indices, unmatched) =
            join_commands(vec![job(12, 20), job(90, 100), job(263, 300)], &args);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].rows, 90..93);
        assert_eq!((rows, indices, unmatched), (8, 4890, 1));
    }
}
