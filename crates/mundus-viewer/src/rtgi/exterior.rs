//! Select a camera-local certified prism from the raster-admitted placement
//! pages and one confirmed base terrain page. The selected draw can be an
//! overview tile; tracing is clipped to the base-page domain it certifies.
use crate::{
    Pilot, SceneIndex,
    frame_budget::FrameBudget,
    stream::Stream,
    terrain::{
        TerrainStream,
        ray::{TerrainRayGeometry, TerrainRayKey, TerrainRaySources},
    },
};
use bevy::camera::visibility::RenderLayers;
use bevy::prelude::*;
use mundus_world::{Bounds, PlacementPages, Sun, TerrainLayout};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Region {
    pub domain: Bounds,
    pub field: Bounds,
    pub coord: Option<[u32; 2]>,
}

impl Region {
    fn new(world: Bounds, eye: Vec3, meters: f32, terrain: Option<TerrainLayout>) -> Option<Self> {
        if !world.contains(eye.to_array()) {
            return None;
        }
        let min = Vec3::from_array(world.min);
        let max = Vec3::from_array(world.max);
        let size = f64::from(meters);
        let snapped = (eye.as_dvec3() / size).floor() * size;
        let mut lo = snapped.as_vec3().max(min);
        let mut hi = (snapped + size).as_vec3().min(max);
        for axis in 0..3 {
            if max[axis] - min[axis] <= meters {
                lo[axis] = min[axis];
                hi[axis] = max[axis];
            } else if lo[axis] == max[axis] {
                lo[axis] = (max[axis] - meters).max(min[axis]);
            }
        }
        let mut domain_lo = lo;
        let mut domain_hi = hi;
        domain_lo.y = min.y;
        domain_hi.y = max.y;
        let mut coord = None;
        if let Some(layout) = terrain {
            let counts = layout.page_counts();
            let cell = std::array::from_fn(|a| {
                let x = f64::from(eye[[0, 2][a]]);
                let u = (x - f64::from(layout.origin[a]))
                    / (f64::from(layout.spacing) * f64::from(TerrainLayout::PAGE_CELLS));
                (u.floor() as u32).min(counts[a] - 1)
            });
            let [a, b] = layout.page_bounds(cell)?;
            for j in 0..2 {
                let i = [0, 2][j];
                if cell[j] > 0 {
                    domain_lo[i] = domain_lo[i].max(a[j]);
                }
                if cell[j] + 1 < counts[j] {
                    domain_hi[i] = domain_hi[i].min(b[j]);
                }
            }
            if (0..2).all(|j| domain_hi[[0, 2][j]] >= a[j] && domain_lo[[0, 2][j]] <= b[j]) {
                coord = Some(cell);
            }
            lo = lo.max(domain_lo);
            hi = hi.min(domain_hi);
        }
        if (hi - lo).min_element() <= 0. {
            return None;
        }
        Some(Self {
            domain: Bounds {
                min: domain_lo.to_array(),
                max: domain_hi.to_array(),
            },
            field: Bounds {
                min: lo.to_array(),
                max: hi.to_array(),
            },
            coord,
        })
    }
}

pub(super) fn overlaps(a: Bounds, b: Bounds) -> bool {
    (0..3).all(|i| a.min[i] <= b.max[i] && b.min[i] <= a.max[i])
}

pub(super) struct Input {
    pub material: Option<AssetId<StandardMaterial>>,
    pub source: Arc<PlacementPages>,
    pub environment: Arc<super::environment::Environment>,
    pub pages: Vec<usize>,
    pub region: Region,
    pub terrain: Option<(TerrainRayKey, Arc<TerrainRayGeometry>)>,
    pub terrain_aabb_overlaps_field: Option<bool>,
}

struct Plan {
    root: Entity,
    region: Region,
    source: Arc<PlacementPages>,
    cursor: usize,
    pages: Vec<usize>,
    draws: Vec<Entity>,
    failed: bool,
}

#[derive(Default, Resource)]
pub(crate) struct Exterior {
    plan: Option<Plan>,
    pub(super) serial: u64,
    pub(super) ready: Option<Arc<Input>>,
    status: Option<Status>,
}

#[derive(PartialEq, Eq, Debug)]
enum Status {
    AwaitingDepth,
    Scanning,
    TerrainUnconfirmed,
    PlacementUnconfirmed(usize),
    TerrainGeometry,
    Admitted,
}

impl Exterior {
    pub(crate) fn route_phase(&self) -> (&'static str, Option<[u32; 2]>) {
        let phase = match (&self.plan, &self.status) {
            (None, Some(Status::AwaitingDepth)) => "awaiting_depth",
            (None, _) => "unselected",
            (Some(plan), _) if plan.failed => "source_failed",
            (_, Some(Status::AwaitingDepth)) => "awaiting_depth",
            (_, Some(Status::TerrainUnconfirmed)) => "terrain_unconfirmed",
            (_, Some(Status::PlacementUnconfirmed(_))) => "placement_unconfirmed",
            (_, Some(Status::TerrainGeometry)) => "terrain_geometry",
            (_, Some(Status::Admitted)) => "admitted",
            _ => "scanning",
        };
        (phase, self.plan.as_ref().and_then(|plan| plan.region.coord))
    }

    fn status(&mut self, status: Status, space: &str) {
        if self.status.as_ref() != Some(&status) {
            info!(
                "ray_irradiance receiver_status space={space} revision={} phase={status:?}",
                self.serial
            );
            self.status = Some(status);
        }
    }
}

fn sun_matches(
    authored: Sun,
    pose: &Transform,
    global: &GlobalTransform,
    light: &DirectionalLight,
) -> bool {
    let [r, g, b] = authored.color;
    *pose == crate::environment::sun_transform(&authored)
        && *global == GlobalTransform::from(*pose)
        && light.illuminance == authored.illuminance
        && light.color == Color::srgb(r, g, b)
}

/// Poll confirmed draw identities before both launch and publication. Stable
/// regions visit only the selected manifest rows, without rereading payloads.
#[expect(
    clippy::too_many_arguments,
    reason = "Bevy injects the independent raster streams, main-camera demand and the mounted world index"
)]
pub(super) fn update(
    mut state: ResMut<Exterior>,
    rt: Res<super::Runtime>,
    stream: Res<Stream>,
    terrain: Res<TerrainStream>,
    sources: Res<TerrainRaySources>,
    meshes: Res<Assets<Mesh>>,
    pilot: Res<Pilot>,
    receiver: Option<Res<super::receiver::Receiver>>,
    index: Res<SceneIndex>,
    suns: Query<(
        &ChildOf,
        &Transform,
        &GlobalTransform,
        &DirectionalLight,
        &RenderLayers,
    )>,
    roots: Query<(&Transform, &GlobalTransform), Without<ChildOf>>,
) {
    let Some((root, source)) = stream.placement_page_source(&pilot.space) else {
        if state.plan.take().is_some() {
            state.ready = None;
            state.serial += 1;
        }
        return;
    };
    let settings = &rt.settings;
    if settings.far_sun && source.terrain_layout().is_some() {
        let identity = roots.get(root).is_ok_and(|(pose, global)| {
            *pose == Transform::IDENTITY && *global == GlobalTransform::IDENTITY
        });
        let current = identity
            && source
                .sun()
                .zip(stream.exterior_sun(&pilot.space))
                .and_then(|(sun, id)| Some((sun, suns.get(id).ok()?)))
                .is_some_and(|(sun, (parent, pose, global, light, layers))| {
                    parent.parent() == root
                        && sun_matches(sun, pose, global, light)
                        && layers == &stream.layers(&pilot.space)
                });
        if !current {
            if state.plan.take().is_some() {
                state.ready = None;
                state.serial += 1;
                info!(
                    "ray_irradiance fallback space={} reason=sun_owner_changed",
                    pilot.space
                );
            }
            return;
        }
    }
    let world = index.space(&pilot.space).unwrap().bounds;
    let layout = source.terrain_layout().copied();
    let focus = match &receiver {
        Some(receiver) => receiver.target(),
        None => Some(Vec3::from_array(pilot.pose.translation)),
    };
    let Some(region) = focus.and_then(|p| Region::new(world, p, settings.field_meters, layout))
    else {
        if state.plan.take().is_some() {
            state.ready = None;
            state.serial += 1;
        }
        if receiver.is_some() {
            state.status(Status::AwaitingDepth, &pilot.space);
        }
        return;
    };
    let state = &mut *state;
    if state
        .plan
        .as_ref()
        .is_none_or(|p| p.root != root || p.region != region || !Arc::ptr_eq(&p.source, source))
    {
        state.serial += 1;
        state.ready = None;
        if receiver.is_some() {
            state.status = None;
            state.status(Status::Scanning, &pilot.space);
            info!(
                "ray_irradiance receiver_region space={} revision={} crossing={} eye={:?} receiver={:?} coord={:?} field_min={:?} field_max={:?}",
                pilot.space,
                state.serial,
                pilot.crossings,
                pilot.pose.translation,
                focus.unwrap().to_array(),
                region.coord,
                region.field.min,
                region.field.max
            );
        }
        state.plan = Some(Plan {
            root,
            region,
            source: source.clone(),
            cursor: 0,
            pages: Vec::new(),
            draws: Vec::new(),
            failed: false,
        });
    }
    let plan = state.plan.as_mut().unwrap();
    if plan.failed {
        return;
    }
    let start = Instant::now();
    let limit = Duration::from_micros(settings.build_budget_us);
    while let Some(page) = source.pages().get(plan.cursor) {
        if overlaps(region.domain, page.bounds) {
            if (plan.pages.len() + 1) as u64 * 32 > settings.geometry_bytes {
                plan.failed = true;
                warn!(
                    "ray_irradiance selection exceeds geometry metadata budget space={}",
                    pilot.space
                );
                return;
            }
            plan.pages.push(plan.cursor);
        }
        plan.cursor += 1;
        if start.elapsed() >= limit {
            return;
        }
    }
    let page = region
        .coord
        .and_then(|coord| terrain.ray_page_at(&pilot.space, root, coord));
    let page_draw =
        |slot: usize| stream.placement_page_draw(&pilot.space, root, source.pages()[slot].id);
    let current = region.coord.is_none()
        || (page.is_some() && terrain.ray_layout(&pilot.space, root) == layout);
    if let Some(input) = &state.ready {
        let matching_page = page.as_ref().map(|p| &p.key) == input.terrain.as_ref().map(|(k, _)| k);
        if current
            && matching_page
            && plan
                .pages
                .iter()
                .zip(&plan.draws)
                .all(|(&slot, &draw)| start.elapsed() < limit && page_draw(slot) == Some(draw))
        {
            return;
        }
        state.ready = None;
        state.serial += 1;
    }
    if !current {
        if receiver.is_some() {
            state.status(Status::TerrainUnconfirmed, &pilot.space);
        }
        return;
    }
    plan.draws.clear();
    for &slot in &plan.pages {
        if start.elapsed() >= limit {
            return;
        }
        let Some(draw) = page_draw(slot) else {
            if receiver.is_some() {
                state.status(Status::PlacementUnconfirmed(slot), &pilot.space);
            }
            return;
        };
        plan.draws.push(draw);
    }
    let Some(environment) = stream.placement_environment(&pilot.space, root, source) else {
        plan.failed = true;
        warn!(
            "ray_irradiance fallback space={} reason=environment_bounds_unavailable",
            pilot.space
        );
        return;
    };
    let mut terrain_aabb_overlaps_field = None;
    let captured = if let Some(page) = page {
        let remaining = limit.checked_sub(start.elapsed()).filter(|t| !t.is_zero());
        let Some(remaining) = remaining else { return };
        let mut budget = FrameBudget::new(remaining, Instant::now);
        let Some(data) = sources.capture(&page, &meshes, &mut budget) else {
            if receiver.is_some() {
                state.status(Status::TerrainGeometry, &pilot.space);
            }
            return;
        };
        let bounds = page.bounds();
        terrain_aabb_overlaps_field = Some(overlaps(
            region.field,
            Bounds {
                min: bounds.min().to_array(),
                max: bounds.max().to_array(),
            },
        ));
        info!(
            "ray_irradiance terrain space={} tile={:?} generation={} min={:?} max={:?} vertices={} triangles={}",
            pilot.space,
            page.key.tile,
            page.key.generation,
            bounds.min(),
            bounds.max(),
            data.positions.len(),
            data.indices.len() / 3
        );
        Some((page.key, data))
    } else {
        None
    };
    let bytes = sources.resident_bytes();
    info!(
        "ray_irradiance admitted space={} root={root:?} revision={} manifest_pages={} selected_pages={} base_coord={:?} terrain_raw_bytes={} terrain_positioned_bytes={}",
        pilot.space,
        state.serial,
        source.pages().len(),
        plan.pages.len(),
        region.coord,
        bytes.0,
        bytes.1
    );
    state.ready = Some(Arc::new(Input {
        material: rt.material.and_then(|s| {
            stream.opaque_page_material(
                &pilot.space,
                root,
                plan.pages.iter().map(|&i| source.pages()[i].id),
                s.texture,
                s.color,
            )
        }),
        source: source.clone(),
        environment: environment.clone(),
        pages: plan.pages.clone(),
        region,
        terrain: captured,
        terrain_aabb_overlaps_field,
    }));
    if receiver.is_some() {
        state.status(Status::Admitted, &pilot.space);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sun_must_match_authored_local_and_global_pose_and_illuminance() {
        let sun = Sun {
            direction: [0.6, -0.8, 0.],
            illuminance: 25.,
            color: [1., 0.5, 0.1],
            shadows: true,
            shadow_distance: 128.,
        };
        let pose = crate::environment::sun_transform(&sun);
        let mut light = DirectionalLight {
            illuminance: 25.,
            color: Color::srgb(1., 0.5, 0.1),
            ..default()
        };
        let global = GlobalTransform::from(pose);
        assert!(sun_matches(sun, &pose, &global, &light));
        assert!(!sun_matches(sun, &pose, &GlobalTransform::IDENTITY, &light));
        assert!(!sun_matches(sun, &Transform::IDENTITY, &global, &light));
        light.illuminance = 0.;
        assert!(!sun_matches(sun, &pose, &global, &light));
    }

    #[test]
    fn domains_follow_camera_without_claiming_adjacent_terrain() {
        let world = Bounds {
            min: [-128., -16., -128.],
            max: [128., 256., 128.],
        };
        let terrain = TerrainLayout {
            origin: [-24., -24.],
            spacing: 1.,
            dimensions: [49, 33],
        };
        let center = Region::new(world, Vec3::new(0., 8., -3.), 64., Some(terrain)).unwrap();
        assert_eq!(center.coord, Some([1, 1]));
        assert_eq!(center.domain.min, [0., -16., -8.]);
        assert_eq!(center.domain.max, [8., 256., 0.]);
        assert_eq!(center.field.max, [8., 64., 0.]);
        let adjacent = Region::new(world, Vec3::new(9., 8., -3.), 64., Some(terrain)).unwrap();
        assert_eq!(adjacent.coord, Some([2, 1]));
        assert_eq!(adjacent.domain.min[0], 8.);
        assert!(adjacent != center);
        let outside = Region::new(world, Vec3::new(128., 8., 100.), 64., Some(terrain)).unwrap();
        assert!(outside.coord.is_none());
        assert_eq!(outside.field.max[0], 128.);
        assert!(!overlaps(center.domain, outside.domain));
    }
}
