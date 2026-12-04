//! Compact unknown caster bounds from the raster room's validated environment.
use bevy::prelude::*;
use mundus_world::{Bounds, SpaceScene};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone)]
pub(crate) struct EnvironmentBudget {
    used: Arc<AtomicU64>,
    limit: u64,
}

pub(crate) struct Environment {
    pub(super) bounds: Box<[Bounds]>,
    pub(super) water_count: usize,
    _charge: Charge,
}

pub(crate) struct Charge {
    bytes: u64,
    used: Arc<AtomicU64>,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl EnvironmentBudget {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            used: Arc::default(),
            limit,
        }
    }

    pub(crate) fn reserve(&self, bytes: u64) -> Option<Charge> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|new| *new <= self.limit)
            })
            .ok()?;
        Some(Charge {
            bytes,
            used: self.used.clone(),
        })
    }

    pub(crate) fn capture(&self, scene: &SpaceScene, world: Bounds) -> Option<Arc<Environment>> {
        let n = scene
            .water_surfaces
            .len()
            .checked_add(scene.grass_patches.len())?;
        let bytes = n.checked_mul(size_of::<Bounds>())? as u64;
        let charge = self.reserve(bytes)?;
        let mut bounds = Vec::with_capacity(n);
        for water in &scene.water_surfaces {
            let mut lo = Vec3::splat(f32::INFINITY);
            let mut hi = Vec3::splat(f32::NEG_INFINITY);
            for &point in &water.vertices {
                lo = lo.min(point.into());
                hi = hi.max(point.into());
            }
            // Authored water keeps its mesh's vertex positions.
            bounds.push(Bounds {
                min: lo.to_array(),
                max: hi.to_array(),
            });
        }
        for grass in &scene.grass_patches {
            // Rendered shadow casters use physical width and the grass shader
            // bounds blade bend; placement heights can span the room.
            let reach = 4.0 * (grass.blade_height[1] + grass.blade_width);
            bounds.push(Bounds {
                min: [grass.min[0] - reach, world.min[1], grass.min[1] - reach],
                max: [grass.max[0] + reach, world.max[1], grass.max[1] + reach],
            });
        }
        Some(Arc::new(Environment {
            bounds: bounds.into_boxed_slice(),
            water_count: scene.water_surfaces.len(),
            _charge: charge,
        }))
    }
}

impl Environment {
    pub(crate) fn bytes(&self) -> u64 {
        std::mem::size_of_val(&*self.bounds) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtgi::exterior::overlaps;
    use mundus_vfs::{Mount, Vfs};
    use mundus_world::{PlacementPages, WORLD_INDEX_KEY, WorldIndex};
    use std::{path::Path, time::Instant};

    #[test]
    fn moving_queries_share_one_immutable_environment_and_replacements_have_separate_charges() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let vfs = Vfs::new(vec![Mount::loose(&root).unwrap()]);
        let world = WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let space = world.space(&world.spawn.space).unwrap();
        let mut metadata = SpaceScene::from_bytes(&vfs.read(&space.scene).unwrap()).unwrap();
        let bytes = ((metadata.grass_patches.len() + metadata.water_surfaces.len())
            * size_of::<Bounds>()) as u64;
        let budget = EnvironmentBudget::new(bytes);
        let first = budget.capture(&metadata, space.bounds).unwrap();
        let garden = Bounds {
            min: [5., -1., 4.],
            max: [7., 2., 6.],
        };
        let pool = Bounds {
            min: [-7., 0., 3.],
            max: [-4., 1., 7.],
        };
        let selected = |e: &Environment, b| {
            e.bounds
                .iter()
                .filter(|&&r| overlaps(r, b))
                .copied()
                .collect::<Vec<_>>()
        };
        let garden_bounds = selected(&first, garden);
        let water_bounds = selected(&first, pool);
        assert!(
            !garden_bounds.is_empty() && !water_bounds.is_empty() && garden_bounds != water_bounds
        );
        let worker = first.clone();
        drop(first);
        assert!(budget.capture(&metadata, space.bounds).is_none());
        metadata.grass_patches.clear();
        metadata.water_surfaces.clear();
        let next = budget.capture(&metadata, space.bounds).unwrap();
        assert!(selected(&next, garden).is_empty());
        assert_eq!(selected(&worker, garden), garden_bounds);
        assert_eq!(budget.used.load(Ordering::Relaxed), bytes);
        drop(worker);
        assert_eq!(budget.used.load(Ordering::Relaxed), 0);
    }

    #[test]
    #[ignore = "requires MUNDUS_RTGI_TEST_PACK pointing to a cooked paged exterior"]
    fn measure_cached_packed_environment_queries() {
        let root = std::env::var_os("MUNDUS_RTGI_TEST_PACK").unwrap();
        let vfs = Vfs::new(vec![Mount::packed(Path::new(&root)).unwrap()]);
        let header = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
        let world = crate::test_content::world(&vfs, header);
        let space = world.space(&world.spawn.space).unwrap();
        let pages = PlacementPages::read(&vfs, world.clone(), &space.id).unwrap();
        let start = Instant::now();
        let metadata = pages.read_metadata().unwrap();
        let decoded = start.elapsed();
        let start = Instant::now();
        let cached = EnvironmentBudget::new(16 << 20)
            .capture(&metadata, space.bounds)
            .unwrap();
        let prepared = start.elapsed();
        let [x, _, z] = world.spawn.pose.translation;
        let x = (x / 64.).floor() * 64.;
        let z = (z / 64.).floor() * 64.;
        for x in [x, x + 64.] {
            let region = Bounds {
                min: [x, space.bounds.min[1], z],
                max: [x + 64., space.bounds.max[1], z + 64.],
            };
            let start = Instant::now();
            let selected = cached
                .bounds
                .iter()
                .filter(|&&b| overlaps(b, region))
                .count();
            println!(
                "x={x} z={z} raster_env_bytes={} raster_decode_ms={:.3} capture_ms={:.3} cached_bytes={} selected={selected} region_query_us={:.2} region_env_reads=0",
                pages.environment_byte_len(),
                decoded.as_secs_f64() * 1000.,
                prepared.as_secs_f64() * 1000.,
                cached.bytes(),
                start.elapsed().as_secs_f64() * 1e6
            );
        }
    }
}
