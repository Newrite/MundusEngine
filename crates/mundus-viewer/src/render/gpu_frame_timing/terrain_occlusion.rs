//! Observational occlusion proof from the same frame's published Wilderness terrain
//! and successful stock camera draws. Writer-side rasterization never changes visibility.
mod budget;
mod connected;
mod priority;
mod raster;
pub(super) mod runtime;
use self::raster::{Projection, Raster};
use super::{Timing, camera_geometry::DrawInput, timeline::Frame};
use crate::{
    Pilot,
    frame_budget::FrameBudget,
    geometry::handle_text,
    render::Surface,
    route::TerrainFlightRoute,
    terrain::{
        TerrainStream,
        ray::{TerrainRayGeometry, TerrainRayKey, TerrainRaySources},
    },
};
use bevy::{
    asset::UntypedAssetId,
    camera::{MainPassResolutionOverride, primitives::Aabb},
    pbr::StaticMeshInstances,
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        camera::TemporalJitter,
        render_resource::Face,
        sync_world::MainEntity,
        view::{ExtractedView, NoIndirectDrawing, RetainedViewEntity},
    },
};
use bevy_wilderness::streamed::SurfaceMaterial;
use mundus_world::TerrainLayout;
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Write},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const CADENCE: u64 = 512;
const WITNESS_BYTES: u64 = 32 << 20;

struct TerrainDraw {
    key: TerrainRayKey,
    mesh: AssetId<Mesh>,
    samples: AssetId<Image>,
    geometry: Arc<TerrainRayGeometry>,
}
#[derive(Clone, Copy)]
struct Group {
    min: Vec3,
    max: Vec3,
    mesh: AssetId<Mesh>,
    material: UntypedAssetId,
}
impl Group {
    fn corners(&self) -> [Vec3; 8] {
        std::array::from_fn(|i| {
            Vec3::new(
                if i & 1 == 0 { self.min.x } else { self.max.x },
                if i & 2 == 0 { self.min.y } else { self.max.y },
                if i & 4 == 0 { self.min.z } else { self.max.z },
            )
        })
    }
}
#[derive(Default)]
struct Draws {
    terrain: BTreeMap<MainEntity, u8>,
    groups: BTreeMap<MainEntity, DrawnGroup>,
}
#[derive(Clone, Copy)]
struct DrawnGroup {
    mask: u8,
    triangles: u64,
    instances: u32,
}
pub(super) struct Sample {
    row: u64,
    camera: RetainedViewEntity,
    projection: Option<Projection>,
    terrain: HashMap<MainEntity, TerrainDraw>,
    groups: HashMap<MainEntity, Group>,
    draws: Draws,
    host_bytes: (u64, u64),
    extract_cpu: Duration,
    candidate_pages: usize,
}
#[derive(Resource, Default)]
pub(super) struct Census {
    sample: Option<Sample>,
    draws: Mutex<Draws>,
}

// Raw surface rows come from the existing publication owner. Keep the witness's
// positioned allocation ledger independent so it cannot displace live RTGI work.
#[derive(Resource)]
struct WitnessGeometry(TerrainRaySources);

impl Census {
    pub(super) fn active(&self) -> bool {
        self.sample.is_some()
    }
    pub(super) fn record(
        &self,
        phase: usize,
        entity: MainEntity,
        material: Option<UntypedAssetId>,
        &DrawInput {
            mesh,
            indices,
            batch,
            grouped,
        }: &DrawInput,
    ) {
        let Some(s) = self.sample.as_ref() else {
            return;
        };
        if let Some(count) = grouped
            && let Some(g) = s.groups.get(&entity)
            && g.mesh == mesh
            && Some(g.material) == material
        {
            let mut draws = self.draws.lock().unwrap();
            let value = draws.groups.entry(entity).or_insert(DrawnGroup {
                mask: 0,
                triangles: u64::from(indices / 3) * u64::from(count),
                instances: count,
            });
            value.mask |= 1 << phase;
        } else if (phase == 0 || phase == 2)
            && batch == 1
            && let Some(t) = s.terrain.get(&entity)
            && t.mesh == mesh
            && Some(t.key.material.untyped()) == material
            && usize::try_from(indices).ok() == Some(t.geometry.indices.len())
        {
            *self
                .draws
                .lock()
                .unwrap()
                .terrain
                .entry(entity)
                .or_default() |= 1 << phase;
        }
    }
}

fn retain_sources(app: &mut App) {
    app.world_mut()
        .get_resource_or_insert_with(|| TerrainRaySources::new(WITNESS_BYTES));
    app.world_mut()
        .get_resource_or_insert_with(|| WitnessGeometry(TerrainRaySources::new(WITNESS_BYTES)));
}
pub(super) fn install(app: &mut App) {
    retain_sources(app);
    app.sub_app_mut(RenderApp)
        .init_resource::<Census>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            prepare
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        )
        .add_systems(
            Render,
            finish
                .after(RenderSystems::Render)
                .before(RenderSystems::Cleanup),
        );
}

type TerrainQuery = (
    &'static ChildOf,
    Entity,
    &'static Mesh3d,
    &'static MeshMaterial3d<SurfaceMaterial>,
    &'static GlobalTransform,
    &'static Aabb,
);
type GroupQuery = (
    Entity,
    &'static Mesh3d,
    &'static MeshMaterial3d<StandardMaterial>,
    &'static GlobalTransform,
    &'static Aabb,
);
type CameraProjection = (
    &'static ExtractedView,
    Option<&'static TemporalJitter>,
    Option<&'static MainPassResolutionOverride>,
);
fn current_page<'a>(
    terrain: &'a TerrainStream,
    space: &str,
    (parent, _, mesh, material, transform, aabb): bevy::ecs::query::ROQueryItem<
        '_,
        '_,
        TerrainQuery,
    >,
    materials: &Assets<SurfaceMaterial>,
) -> Option<(crate::terrain::ray::TerrainRayPage<'a>, AssetId<Image>)> {
    if *transform != GlobalTransform::IDENTITY {
        return None;
    }
    let layout = terrain.ray_layout(space, parent.parent())?;
    let width = f64::from(layout.spacing) * f64::from(TerrainLayout::PAGE_CELLS);
    let center = [aabb.center.x, aabb.center.z];
    let coord = std::array::from_fn(|i| {
        ((f64::from(center[i]) - f64::from(layout.origin[i])) / width).floor() as u32
    });
    let page = terrain.ray_page_at(space, parent.parent(), coord)?;
    let mat = materials.get(material.id())?;
    let samples = mat.extension.samples.id();
    (page.key.material == material.id()
        && mat.base.alpha_mode == AlphaMode::Opaque
        && mat.base.cull_mode == Some(Face::Back)
        && mat.base.depth_bias == 0.
        && page.matches_draw(mesh.id(), samples))
    .then_some((page, samples))
}
fn group_bounds(transform: &GlobalTransform, aabb: &Aabb) -> Option<[Vec3; 2]> {
    let center = Vec3::from(aabb.center);
    let half = Vec3::from(aabb.half_extents);
    if *transform != GlobalTransform::IDENTITY
        || !center.is_finite()
        || !half.is_finite()
        || half.min_element() < 0.
    {
        return None;
    }
    let pad = (center.abs() + half + Vec3::ONE) * (64. * f32::EPSILON) + 0.01;
    Some([center - half - pad, center + half + pad])
}
#[expect(
    clippy::too_many_arguments,
    reason = "The extraction system reads the pilot, route, published terrain and both tracked asset stores from the main world"
)]
fn extract(
    mut census: ResMut<Census>,
    route: Extract<Res<TerrainFlightRoute>>,
    surface: Extract<Option<Res<Surface>>>,
    pilot: Extract<Res<Pilot>>,
    terrain: Extract<Res<TerrainStream>>,
    sources: Extract<Res<TerrainRaySources>>,
    witness: Extract<Res<WitnessGeometry>>,
    meshes: Extract<Res<Assets<Mesh>>>,
    materials: Extract<Res<Assets<SurfaceMaterial>>>,
    pages: Extract<Query<TerrainQuery>>,
    groups: Extract<Query<GroupQuery, With<StaticMeshInstances>>>,
) {
    census.sample = None;
    let row = route.recorded_rows();
    if row == 0 || (!row.is_multiple_of(CADENCE) && route.first_return_row() != Some(row)) {
        return;
    }
    let Some(surface) = surface.as_ref() else {
        return;
    };
    let start = Instant::now();
    let mut sample = Sample {
        row,
        camera: RetainedViewEntity::new(surface.main_camera.into(), None, 0),
        projection: None,
        terrain: default(),
        groups: default(),
        draws: default(),
        host_bytes: (0, 0),
        extract_cpu: Duration::ZERO,
        candidate_pages: 0,
    };
    let mut budget = FrameBudget::new(Duration::from_millis(20), Instant::now);
    for draw @ (_, e, mesh, ..) in &pages {
        // Only the ingested, identity-transformed raster patch is certified. Stale
        // material/mesh/texture handles, custom shading and a missing cut fail open.
        let Some((page, samples)) = current_page(&terrain, &pilot.space, draw, &materials) else {
            continue;
        };
        sample.candidate_pages += 1;
        let Some(geometry) = witness.0.capture(&page, &meshes, &mut budget) else {
            continue;
        };
        sample.terrain.insert(
            e.into(),
            TerrainDraw {
                key: page.key,
                mesh: mesh.id(),
                samples,
                geometry,
            },
        );
    }
    for (entity, mesh, mat, transform, aabb) in &groups {
        let Some([min, max]) = group_bounds(transform, aabb) else {
            continue;
        };
        sample.groups.insert(
            entity.into(),
            Group {
                min,
                max,
                mesh: mesh.id(),
                material: mat.id().untyped(),
            },
        );
    }
    sample.host_bytes = (sources.resident_bytes().0, witness.0.resident_bytes().1);
    sample.extract_cpu = start.elapsed();
    census.sample = Some(sample);
}

fn prepare(
    mut census: ResMut<Census>,
    timing: Res<Timing>,
    views: Query<CameraProjection, With<NoIndirectDrawing>>,
) {
    let Some(s) = census.sample.as_mut() else {
        return;
    };
    if timing
        .timeline
        .frame
        .as_ref()
        .is_none_or(|f| f.row() != s.row)
    {
        census.sample = None;
        return;
    }
    let Some((view, jitter, resolution)) = views
        .iter()
        .find(|(v, _, _)| v.retained_view_entity == s.camera)
    else {
        return;
    };
    s.projection = view_projection(view, jitter, resolution);
}

fn view_projection(
    view: &ExtractedView,
    jitter: Option<&TemporalJitter>,
    resolution: Option<&MainPassResolutionOverride>,
) -> Option<Projection> {
    let size = resolution.map_or(view.viewport.zw(), |r| r.0);
    if size.min_element() == 0 {
        return None;
    }
    let mut projection = view.clip_from_view;
    let inv = view.world_from_view.to_matrix().inverse();
    let clip = if let Some(jitter) = jitter {
        jitter.jitter_projection(&mut projection, size.as_vec2());
        projection * inv
    } else {
        view.clip_from_world.unwrap_or_else(|| projection * inv)
    };
    clip.is_finite()
        .then_some(Projection { matrix: clip, size })
}

fn finish(mut census: ResMut<Census>, mut timing: ResMut<Timing>) {
    let Some(mut sample) = census.sample.take() else {
        return;
    };
    sample.draws = std::mem::take(census.draws.get_mut().unwrap());
    if let Some(f) = timing
        .timeline
        .frame
        .as_mut()
        .filter(|f| f.row() == sample.row)
    {
        f.terrain_occlusion = Some(Box::new(sample))
    }
}

fn line(out: &mut impl Write, value: serde_json::Value) -> io::Result<()> {
    serde_json::to_writer(&mut *out, &value)?;
    writeln!(out)
}
pub(super) fn write(frame: &Frame, out: &mut impl Write) -> io::Result<()> {
    let Some(s) = &frame.terrain_occlusion else {
        return Ok(());
    };
    let Some(projection) = &s.projection else {
        return line(out, json!({"row":s.row,"record":"missing_direct_view"}));
    };
    let start = Instant::now();
    let mut raster = Raster::new(Projection {
        matrix: projection.matrix,
        size: projection.size,
    });
    let mut used = 0;
    for (entity, mask) in &s.draws.terrain {
        if *mask != 5 {
            continue;
        }
        let t = &s.terrain[entity];
        for idx in t.geometry.indices.as_chunks::<3>().0 {
            raster.insert(idx.map(|i| Vec3::from_array(t.geometry.positions[i as usize])));
        }
        used += 1;
        line(
            out,
            json!({"row":s.row,"record":"terrain","entity":entity.id().to_bits(),"tile":format!("{:?}",t.key.tile),
            "root":t.key.root.to_bits(),"revision":t.key.room_revision,"generation":t.key.generation,"edit_epoch":t.key.edit_epoch,
            "mesh":handle_text(t.mesh),"material":handle_text(t.key.material),"samples":handle_text(t.samples),
            "positions":&t.geometry.positions[..],"indices":&t.geometry.indices[..]}),
        )?;
    }
    for (entity, draw) in &s.draws.groups {
        let g = s.groups[entity];
        let proof = projection
            .bounds(g.corners())
            .map(|(bounds, near)| raster.query(bounds, near));
        line(
            out,
            json!({"row":s.row,"record":"group","entity":entity.id().to_bits(),"mesh":handle_text(g.mesh),
            "min":g.min.to_array(),"max":g.max.to_array(),"passes":draw.mask,"triangles":draw.triangles,"instances":draw.instances,
            "whole":proof.as_ref().is_some_and(|p|p.whole),"cells":proof.as_ref().is_some_and(|p|p.tiled),"projected":proof.is_some(),
            "oracle_failed":proof.as_ref().is_some_and(|p|p.oracle_failed)}),
        )?;
    }
    line(
        out,
        json!({"row":s.row,"record":"sample","camera":s.camera.main_entity.id().to_bits(),"clip_from_world":projection.matrix.to_cols_array(),
        "resolution":projection.size.to_array(),"candidate_pages":s.candidate_pages,"captured_pages":s.terrain.len(),"drawn_pages":used,
        "cell_pixels":raster.cell_pixels,"budget_skipped_triangles":raster.budget_skipped,
        "drawn_groups":s.draws.groups.len(),"raw_host_bytes":s.host_bytes.0,"positioned_host_bytes":s.host_bytes.1,
        "extract_cpu_us":s.extract_cpu.as_micros(),"analyze_write_us":start.elapsed().as_micros()}),
    )?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terrain_occlusion_keeps_rtgi_source_ownership_and_separate_positioned_budget() {
        let mut app = App::new();
        let original = TerrainRaySources::new(19);
        app.insert_resource(original.clone());
        retain_sources(&mut app);
        assert!(
            app.world()
                .resource::<TerrainRaySources>()
                .same_owner(&original)
        );
        assert!(
            !app.world()
                .resource::<WitnessGeometry>()
                .0
                .same_owner(&original)
        );
    }
}
