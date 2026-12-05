use std::num::NonZeroU32;
use std::sync::Arc;

use super::{AlphaKey, MaterialTextures, PreparedPlacements};
use crate::{ModelSlots, texture::SubjectBounds, transform};
use bevy::{
    camera::primitives::Aabb,
    math::{Affine3A, DVec3},
    pbr::{StaticMeshInstances, StaticMeshPagePool},
    prelude::*,
};
use mundus_world::hlod::{HlodLevel, HlodNode, donors::geometry::GroupPlacementBases};
use mundus_world::{BaseAlpha, BaseGeometry, Bounds, NativeWorld};

#[derive(Clone)]
pub(super) struct BatchSettings {
    pub origin: [f32; 3],
    pub cell_meters: NonZeroU32,
    pub capacity: u32,
    pub model_page_budget: Option<Arc<bevy::render::dedicated_memory::DedicatedGpuBudget>>,
    pub model_page_pool: Option<Arc<StaticMeshPagePool>>,
    pub forest_leaves: Option<Arc<GroupPlacementBases>>,
}

#[derive(Default)]
pub(super) struct BatchPlan {
    pub groups: Vec<Batch>,
    pub by_ordinal: Vec<Option<usize>>,
    pub reserved_bytes: u64,
}

pub(super) struct Batch {
    pub first: usize,
    pub count: u32,
    pub geometry: BatchGeometry,
    pub bounds: Aabb,
    pub max_member_widths: Vec3,
    pub instances: StaticMeshInstances,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum BatchGeometry {
    Mesh(usize),
    Primitive(usize),
}

impl BatchGeometry {
    pub(super) fn local_bounds(self, world: &NativeWorld) -> Bounds {
        match self {
            Self::Mesh(slot) => world.meshes()[slot].bounds,
            Self::Primitive(slot) => {
                let BaseGeometry::Primitive { primitive } = &world.render_bases()[slot].geometry
                else {
                    unreachable!("prepared primitive batch");
                };
                let half = SubjectBounds::primitive_half_extent(*primitive);
                Bounds {
                    min: (-half).to_array(),
                    max: half.to_array(),
                }
            }
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    // Opaque groups keep their existing order and get first claim on the budget.
    alpha: AlphaKey,
    geometry: BatchGeometry,
    color: [u32; 3],
    textures: MaterialTextures,
    lod_material_profile: Option<usize>,
    part: usize,
    cell: BatchCell,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum BatchCell {
    Room([i64; 3]),
    ForestLeaf { leaf: HlodNode, height: i64 },
}

fn batch_cell(
    position: [f32; 3],
    origin: [f32; 3],
    cell_meters: f64,
    forest: bool,
) -> Option<BatchCell> {
    let cell = std::array::from_fn(|axis| {
        ((f64::from(position[axis]) - f64::from(origin[axis])) / cell_meters).floor()
    });
    // At this scale adjacent integer cells cease to be distinguishable in f64.
    if cell
        .iter()
        .any(|x| !x.is_finite() || x.abs() >= (1u64 << 52) as f64)
    {
        return None;
    }
    let cell = cell.map(|x| x as i64);
    if forest {
        // Canonical packet ownership follows placement origin in world X/Z.
        // Keep the ordinary vertical subdivision.
        let [x, _, z] = position;
        let leaf = HlodNode::from_world_xz(HlodLevel::Cell128, [x, z]).ok()?;
        Some(BatchCell::ForestLeaf {
            leaf,
            height: cell[1],
        })
    } else {
        Some(BatchCell::Room(cell))
    }
}

impl BatchPlan {
    pub fn build(
        placements: &PreparedPlacements,
        world: &NativeWorld,
        slots: &ModelSlots,
        settings: BatchSettings,
    ) -> Self {
        let mut plan = Self::default();
        let stride = StaticMeshInstances::instance_stride();
        let capacity = settings.capacity.min(256) as usize;
        if capacity < 2
            || settings
                .model_page_budget
                .as_ref()
                .is_some_and(|budget| budget.pressure() > 0)
        {
            return plan;
        }
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.worker.static_mesh_batches").entered();
        let cell_meters = f64::from(settings.cell_meters.get());
        let mut candidates = Vec::new();
        for ordinal in 0..placements.index.len() {
            let subject = placements.index.subject(ordinal);
            let (placement, part) = placements.index.draw_part(ordinal);
            let p = &placements.records[placement];
            let base_slot = slots.bases[&p.base];
            let parts = world.draw_parts(base_slot);
            let base = &parts[part];
            let alpha = match base.alpha {
                BaseAlpha::Opaque {} => AlphaKey::Opaque,
                BaseAlpha::Mask { cutoff } => AlphaKey::Mask(cutoff.to_bits()),
                BaseAlpha::Blend { .. } => continue,
            };
            let geometry = match subject.mesh {
                Some(mesh) if world.meshes()[mesh].skin.is_none() => BatchGeometry::Mesh(mesh),
                None if matches!(alpha, AlphaKey::Mask(_)) => BatchGeometry::Primitive(base_slot),
                _ => continue,
            };
            let forest = matches!(geometry, BatchGeometry::Mesh(_))
                && parts.len() == 1
                && p.marker.is_none()
                && settings
                    .forest_leaves
                    .as_ref()
                    .is_some_and(|bases| bases.contains(&p.base));
            let Some(cell) = batch_cell(p.pose.translation, settings.origin, cell_meters, forest)
            else {
                continue;
            };
            candidates.push((
                Key {
                    alpha,
                    geometry,
                    color: base.color.map(f32::to_bits),
                    textures: subject.textures,
                    // A forest base may choose a distinct spatial recipe even
                    // when its ordinary mesh and material profile are shared.
                    lod_material_profile: (!base.lod_materials.is_empty()).then(|| {
                        if forest {
                            base_slot
                        } else {
                            slots.lod_material_profiles[&(base_slot, part)]
                        }
                    }),
                    part,
                    cell,
                },
                ordinal,
            ));
        }
        // The ordinal tie-break preserves authored order inside each draw.
        candidates.sort_unstable();
        let chunks = candidates
            .chunk_by(|a, b| a.0 == b.0)
            .flat_map(|run| run.chunks(capacity));
        let multi_row = chunks.clone().filter(|chunk| chunk.len() >= 2);
        // Spend headroom on forest singletons after the existing admission prefix.
        let forest_singletons = settings
            .forest_leaves
            .is_some()
            .then_some(chunks)
            .into_iter()
            .flatten()
            .filter(|chunk| {
                chunk.len() == 1 && matches!(chunk[0].0.cell, BatchCell::ForestLeaf { .. })
            });
        for chunk in multi_row.chain(forest_singletons) {
            let count = chunk.len();
            let poses: Vec<_> = chunk
                .iter()
                .map(|(_, i)| {
                    let ordinal = placements.index.placement_ordinal(*i);
                    transform(placements.records[ordinal].pose).compute_affine()
                })
                .collect();
            let geometry = chunk[0].0.geometry;
            let Some((bounds, max_member_widths)) =
                union_bounds(&poses, geometry.local_bounds(world))
            else {
                continue;
            };
            let Some(instances) = StaticMeshInstances::new(poses.into()) else {
                continue;
            };
            if plan.by_ordinal.is_empty() {
                plan.by_ordinal.resize(placements.index.len(), None);
            }
            for (_, ordinal) in chunk {
                plan.by_ordinal[*ordinal] = Some(plan.groups.len());
            }
            plan.groups.push(Batch {
                first: chunk[0].1,
                count: count as u32,
                geometry,
                bounds,
                max_member_widths,
                instances,
            });
            plan.reserved_bytes += stride * count as u64;
        }
        let groups = plan.groups.iter_mut().map(|group| &mut group.instances);
        if let Some(budget) = &settings.model_page_budget {
            let admitted = if let Some(pool) = &settings.model_page_pool {
                StaticMeshInstances::admit_pooled_pages(groups, settings.capacity, pool)
            } else {
                StaticMeshInstances::admit_pages(groups, settings.capacity, budget)
            };
            if admitted == 0 {
                return Self::default();
            }
            if admitted < plan.groups.len() {
                for group in plan.groups.drain(admitted..) {
                    plan.reserved_bytes -= stride * u64::from(group.count);
                }
                for slot in &mut plan.by_ordinal {
                    if slot.is_some_and(|index| index >= admitted) {
                        *slot = None;
                    }
                }
            }
        } else {
            StaticMeshInstances::assign_pages(groups, settings.capacity);
        }
        plan
    }
}

// Bound the same affine rows that the renderer uploads. For each coordinate the
// absolute sum bounds rounding in the three f32 products and three additions.
pub(super) fn union_bounds(poses: &[Affine3A], local: Bounds) -> Option<(Aabb, Vec3)> {
    let mut low = DVec3::splat(f64::INFINITY);
    let mut high = -low;
    let mut widths = DVec3::ZERO;
    for pose in poses {
        let mut min = pose.translation.as_dvec3();
        let mut max = min;
        let mut magnitude = min.abs();
        for (axis, (a, b)) in [
            pose.matrix3.x_axis,
            pose.matrix3.y_axis,
            pose.matrix3.z_axis,
        ]
        .into_iter()
        .zip(local.min.into_iter().zip(local.max))
        {
            let a = axis.as_dvec3() * f64::from(a);
            let b = axis.as_dvec3() * f64::from(b);
            min += a.min(b);
            max += a.max(b);
            magnitude += a.abs().max(b.abs());
        }
        // If an intermediate f32 sum can overflow, leave these placements on their direct path.
        if magnitude.max_element() >= f64::from(f32::MAX) {
            return None;
        }
        let pad = magnitude * (8.0 * f64::from(f32::EPSILON))
            + DVec3::splat(8.0 * f64::from(f32::MIN_POSITIVE));
        low = low.min(min - pad);
        high = high.max(max + pad);
        widths = widths.max(max - min + 2.0 * pad);
    }
    let center = low.midpoint(high).as_vec3();
    let half = (high - center.as_dvec3())
        .max(center.as_dvec3() - low)
        .as_vec3()
        .to_array()
        .map(f32::next_up);
    let half = Vec3::from_array(half);
    let widths = Vec3::from_array(widths.as_vec3().to_array().map(f32::next_up));
    (center.is_finite() && half.is_finite()).then(|| {
        (
            Aabb {
                center: center.into(),
                half_extents: half.into(),
            },
            widths,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SceneIndex, config::DEFAULT_STATIC_MESH_BATCH_CELL_METERS};
    use mundus_vfs::{Mount, Vfs};
    use mundus_world::{
        Placement, PlacementMarker, Pose, Primitive, RecordBase, TextureFormat, WorldIndex,
        records_native::authoring::{AuthoredGeometry, AuthoredMaterial, NativeAuthoring},
    };
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::Arc,
    };
    use std::{fs, path::Path};

    #[test]
    fn pooled_placement_pages_share_storage_and_reuse_cancelled_ranges() {
        let mut app = App::new();
        let stride = StaticMeshInstances::instance_stride();
        let (other, _) = crate::memory::install(
            &mut app,
            crate::memory::Settings {
                streaming_limit_bytes: std::num::NonZeroU64::new(20 * stride),
                ..default()
            },
        );
        let account = app.world().resource::<crate::memory::Memory>().account(
            crate::memory::Consumer::StaticModel,
            crate::memory::BackingKind::Dedicated,
        );
        let pool =
            StaticMeshPagePool::new(Arc::new(crate::memory::dedicated_render_budget(account)));
        let admit = |count| {
            let mut group =
                StaticMeshInstances::new(vec![Affine3A::IDENTITY; count].into()).unwrap();
            assert_eq!(
                StaticMeshInstances::admit_pooled_pages([&mut group], 256, &pool),
                1
            );
            group
        };
        let first = admit(5);
        let second = admit(7);
        assert_eq!(first.instance_range(), 0..5);
        assert_eq!(second.instance_range(), 5..12);
        let first_backing = first.page_ref().unwrap().backing().unwrap();
        let second_backing = second.page_ref().unwrap().backing().unwrap();
        assert_eq!(first_backing.identity, second_backing.identity);
        assert_eq!(second_backing.live_pages, 2);
        assert_eq!(second_backing.bytes, 20 * stride);
        assert_eq!(other.free(), 0);
        drop(first);
        assert_eq!(admit(5).instance_range(), 0..5);
        assert_eq!(other.free(), 0);
        drop(second);
        // The larger reservation is denied. The exact allocation must still fit.
        let exact = admit(17);
        assert_eq!(exact.instance_range(), 0..17);
        assert_eq!(other.free(), 3 * stride);
    }

    #[test]
    fn aliases_share_ordinary_batches_only_when_every_lod_surface_matches() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let assets = Vfs::new(vec![Mount::loose(&source).unwrap()]);
        let mut world = WorldIndex::from_bytes(include_bytes!(
            "../../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let package = crate::test_content::portal_document();
        let mut author = NativeAuthoring::new(package.id.clone(), Some(package)).unwrap();
        let stock = "mundus.base:0x1"
            .parse::<mundus_records::RecordKey>()
            .unwrap();
        let tier = |author: &mut NativeAuthoring, name, alpha| {
            author
                .material(
                    name,
                    AuthoredMaterial {
                        color: [0.2, 0.5, 0.1],
                        alpha,
                        ..default()
                    },
                )
                .unwrap()
        };
        let opaque = tier(&mut author, "alias-opaque", BaseAlpha::Opaque {});
        let masked = tier(&mut author, "alias-mask", BaseAlpha::Mask { cutoff: 0.4 });
        for (id, tiers) in [
            ("lod-a", [(2, opaque.clone())].into()),
            ("lod-b", [(1, stock.clone()), (2, opaque)].into()),
            ("lod-c", [(2, masked)].into()),
        ] {
            let definition = author
                .object(
                    id,
                    AuthoredGeometry::Mesh("world/portal-lab/meshes/sculpture.mesh".into()),
                    stock.clone(),
                    &tiers,
                )
                .unwrap();
            world.record_bases.push(RecordBase {
                id: id.into(),
                definition,
                origin: None,
            });
        }
        let world =
            crate::test_content::from_document(&assets, Arc::new(world), &author.into_document());
        let index = SceneIndex::new(world);
        let placements = PreparedPlacements::new(
            ["lod-a", "lod-b", "lod-c", "lod-c"]
                .into_iter()
                .enumerate()
                .map(|(i, base)| Placement {
                    id: format!("lod-{i}"),
                    base: base.into(),
                    marker: None,
                    origin: None,
                    pose: Pose {
                        translation: [i as f32, 0., 0.],
                        ..Pose::IDENTITY
                    },
                })
                .collect(),
            &index.0,
            &index.2,
            false,
        )
        .unwrap();
        let plan = BatchPlan::build(
            &placements,
            &index.0,
            &index.2,
            BatchSettings {
                origin: [0.; 3],
                cell_meters: DEFAULT_STATIC_MESH_BATCH_CELL_METERS,
                capacity: 64,
                model_page_budget: None,
                model_page_pool: None,
                forest_leaves: None,
            },
        );
        assert_eq!(plan.by_ordinal, [Some(0), Some(0), Some(1), Some(1)]);
        assert!(plan.groups.iter().all(|batch| batch.count == 2));
    }

    #[test]
    fn packed_forest_batches_split_the_reproduced_shifted_cell_and_keep_marked_stock() {
        let world = WorldIndex::from_bytes(include_bytes!(
            "../../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let index = SceneIndex::new(crate::test_content::portal_world(Arc::new(world)));
        let records = [6263.5493, 6263.3184, 6272.0, 6280.0, 6264.0, 6275.0]
            .into_iter()
            .enumerate()
            .map(|(i, x)| Placement {
                id: format!("stock-{i}"),
                base: "sculpture".into(),
                marker: (i >= 4).then_some(PlacementMarker::Inspectable),
                origin: None,
                pose: Pose {
                    translation: [x, 197.0, 1551.0],
                    ..Pose::IDENTITY
                },
            })
            .collect();
        let placements = PreparedPlacements::new(records, &index.0, &index.2, false).unwrap();
        let build = |forest_leaves, model_page_budget| {
            BatchPlan::build(
                &placements,
                &index.0,
                &index.2,
                BatchSettings {
                    origin: [-30000.0, -240.0, -30000.0],
                    cell_meters: NonZeroU32::new(128).unwrap(),
                    capacity: 256,
                    forest_leaves,
                    model_page_budget,
                    model_page_pool: None,
                },
            )
        };
        let ordinary = build(None, None);
        assert_eq!(ordinary.groups.len(), 1);
        assert_eq!(ordinary.groups[0].count, 6);

        let bases =
            GroupPlacementBases::try_from(BTreeSet::from(["sculpture".to_owned()])).unwrap();
        let bases = Arc::new(bases);
        let aligned = build(Some(bases.clone()), None);
        assert_eq!(aligned.groups.len(), 3);
        let group = |row: usize| aligned.by_ordinal[row].unwrap();
        assert_eq!(group(0), group(1));
        assert_eq!(group(2), group(3));
        assert_eq!(group(4), group(5));
        assert_ne!(group(0), group(2));
        assert_ne!(group(0), group(4));
        assert_ne!(group(2), group(4));
        assert_eq!(aligned.reserved_bytes, ordinary.reserved_bytes);

        let stride = StaticMeshInstances::instance_stride();
        let mut app = App::new();
        let (other, _) = crate::memory::install(
            &mut app,
            crate::memory::Settings {
                streaming_limit_bytes: std::num::NonZeroU64::new(6 * stride),
                ..default()
            },
        );
        let account = app.world().resource::<crate::memory::Memory>().account(
            crate::memory::Consumer::StaticModel,
            crate::memory::BackingKind::Dedicated,
        );
        let budget = Arc::new(crate::memory::dedicated_render_budget(account));
        let occupied = other.reserve(2 * stride).unwrap();
        let partial = build(Some(bases.clone()), Some(budget.clone()));
        assert_eq!(partial.groups.len(), 2);
        assert_eq!(partial.reserved_bytes, 4 * stride);
        assert_eq!(partial.by_ordinal.iter().filter(|x| x.is_none()).count(), 2);
        assert_eq!(other.free(), 0);
        assert!(
            build(Some(bases.clone()), Some(budget.clone()))
                .by_ordinal
                .iter()
                .all(Option::is_none)
        );
        drop(partial);
        drop(occupied);

        // Three draws share one unallocated page. Canceling one group must not
        // release the reservation while its siblings still own ranges.
        let mut full = build(Some(bases), Some(budget));
        assert_eq!(full.groups.len(), 3);
        assert_eq!(full.groups[0].instances.page_instance_count(), 6);
        full.groups.pop();
        assert_eq!(other.free(), 0);
        drop(full);
        assert_eq!(other.free(), 6 * stride);
    }

    #[test]
    fn packed_forest_singletons_use_only_headroom_after_multi_row_stock() {
        let world = WorldIndex::from_bytes(include_bytes!(
            "../../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let index = SceneIndex::new(crate::test_content::portal_world(Arc::new(world)));
        let records = [
            ("sculpture", 1152., None),
            ("sculpture", 1280., None),
            ("sculpture", 1296., None),
            ("sculpture", 1408., Some(PlacementMarker::Inspectable)),
            ("obelisk", 1536., None),
        ]
        .into_iter()
        .enumerate()
        .map(|(ordinal, (base, x, marker))| Placement {
            id: format!("stock-{ordinal}"),
            base: base.into(),
            marker,
            origin: None,
            pose: Pose {
                translation: [x, 0., 0.],
                ..Pose::IDENTITY
            },
        })
        .collect();
        let placements = PreparedPlacements::new(records, &index.0, &index.2, false).unwrap();
        let bases = Arc::new(
            GroupPlacementBases::try_from(BTreeSet::from(["sculpture".to_owned()])).unwrap(),
        );
        let build = |forest_leaves, model_page_budget| {
            BatchPlan::build(
                &placements,
                &index.0,
                &index.2,
                BatchSettings {
                    origin: [0.; 3],
                    cell_meters: NonZeroU32::new(128).unwrap(),
                    capacity: 256,
                    forest_leaves,
                    model_page_budget,
                    model_page_pool: None,
                },
            )
        };
        let usual_mapping = [None, Some(0), Some(0), None, None];
        assert_eq!(build(None, None).by_ordinal, usual_mapping);

        let stride = StaticMeshInstances::instance_stride();
        let forest = build(Some(bases.clone()), None);
        assert_eq!(forest.by_ordinal, [Some(1), Some(0), Some(0), None, None]);
        assert_eq!(forest.reserved_bytes, 3 * stride);
        let singleton = &forest.groups[1];
        assert_eq!(singleton.count, 1);
        assert_eq!(singleton.instances.page_instance_count(), 3);
        assert_eq!(
            singleton.instances.transforms(),
            &[transform(placements.records[0].pose).compute_affine()]
        );

        let mut app = App::new();
        let (other, _) = crate::memory::install(
            &mut app,
            crate::memory::Settings {
                streaming_limit_bytes: std::num::NonZeroU64::new(2 * stride),
                ..default()
            },
        );
        let account = app.world().resource::<crate::memory::Memory>().account(
            crate::memory::Consumer::StaticModel,
            crate::memory::BackingKind::Dedicated,
        );
        let budget = Arc::new(crate::memory::dedicated_render_budget(account));
        let limited = build(Some(bases), Some(budget));
        assert_eq!(limited.by_ordinal, usual_mapping);
        assert_eq!(limited.groups.len(), 1);
        assert_eq!(limited.reserved_bytes, 2 * stride);
        assert_eq!(other.free(), 0);
        drop(limited);
        assert_eq!(other.free(), 2 * stride);
    }

    #[test]
    fn forest_cell_uses_signed_canonical_xz_and_preserves_height_subdivision() {
        let origin = [-1000.0, -240.0, -1000.0];
        let west = [-128.01, 145.0, -128.0];
        let east = [-128.0, 145.0, -128.0];
        assert_eq!(
            batch_cell(west, origin, 128.0, false),
            batch_cell(east, origin, 128.0, false)
        );
        assert_eq!(
            batch_cell(west, origin, 128.0, true),
            Some(BatchCell::ForestLeaf {
                leaf: HlodNode::new(HlodLevel::Cell128, [-2, -1]).unwrap(),
                height: 3
            })
        );
        assert_eq!(
            batch_cell(east, origin, 128.0, true),
            Some(BatchCell::ForestLeaf {
                leaf: HlodNode::new(HlodLevel::Cell128, [-1, -1]).unwrap(),
                height: 3
            })
        );
        assert_ne!(
            batch_cell(east, origin, 128.0, true),
            batch_cell([-128.0, 100.0, -128.0], origin, 128.0, true)
        );
    }

    #[test]
    fn partition_preserves_ordinals_materials_bounds_and_limits() {
        for cell_meters in [
            DEFAULT_STATIC_MESH_BATCH_CELL_METERS,
            NonZeroU32::new(256).unwrap(),
        ] {
            assert_partition(cell_meters);
        }
    }

    fn assert_partition(cell_meters: NonZeroU32) {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let overlay = tempfile::tempdir().unwrap();
        let assets = Vfs::new(vec![
            Mount::loose(&source).unwrap(),
            Mount::loose(overlay.path()).unwrap(),
        ]);
        let mut world = WorldIndex::from_bytes(include_bytes!(
            "../../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let package = crate::test_content::portal_document();
        let mut author = NativeAuthoring::new(package.id.clone(), Some(package)).unwrap();
        let stock_color = [0.8, 0.6, 0.4];
        let mosaic = "mundus.base:0x20"
            .parse::<mundus_records::RecordKey>()
            .unwrap();
        let solar = "mundus.base:0x21"
            .parse::<mundus_records::RecordKey>()
            .unwrap();
        let opaque = BaseAlpha::Opaque {};
        let masked = BaseAlpha::Mask { cutoff: 0.5 };
        let blended = BaseAlpha::Blend { opacity: 1.0 };
        let sculpture = world
            .meshes
            .iter()
            .find(|mesh| mesh.id == "sculpture")
            .unwrap()
            .clone();
        let mut weighted = sculpture.clone();
        weighted.id = "weighted".into();
        weighted.key = "world/portal-lab/meshes/weighted.mesh".into();
        weighted.lods.truncate(1);
        weighted.skin = Some(mundus_world::SkinLayout {
            palette_translation_bound: 1.0,
            joint_count: 5,
            rig_bytes: 32,
        });
        // This fixture classifies skin from a checked resource descriptor. No
        // skin body is decoded by BatchPlan.
        let weighted_path = overlay.path().join(&weighted.key);
        fs::create_dir_all(weighted_path.parent().unwrap()).unwrap();
        fs::write(
            &weighted_path,
            vec![0; weighted.byte_len().unwrap() as usize],
        )
        .unwrap();
        let weighted_key = weighted.key.clone();
        world.meshes.push(weighted);
        let mut metallic_roughness = world
            .textures
            .iter()
            .find(|texture| texture.id == "mosaic")
            .unwrap()
            .clone();
        let texture_data = assets.read(&metallic_roughness.key).unwrap();
        metallic_roughness.id = "sculpture-mr".into();
        metallic_roughness.key = "world/portal-lab/textures/sculpture-mr.rgba8".into();
        metallic_roughness.format = TextureFormat::MetallicRoughness;
        let texture_path = overlay.path().join(&metallic_roughness.key);
        fs::create_dir_all(texture_path.parent().unwrap()).unwrap();
        fs::write(texture_path, texture_data).unwrap();
        let mr = author.texture("sculpture-mr", &metallic_roughness).unwrap();
        world.textures.push(metallic_roughness);

        let box_shape = Primitive::Box {
            size: [21.0, 0.4, 13.0],
        };
        let mesh = || AuthoredGeometry::Mesh(sculpture.key.clone());
        let floor = || AuthoredGeometry::Primitive(box_shape);
        let skin = || AuthoredGeometry::Mesh(weighted_key.clone());
        for (id, geometry, color, alpha, color_texture, metal) in [
            ("tinted", mesh(), [0.125, 0.6, 0.4], opaque, &mosaic, None),
            ("other-paint", mesh(), stock_color, opaque, &solar, None),
            ("surfaced", mesh(), stock_color, opaque, &mosaic, Some(mr)),
            ("masked", mesh(), stock_color, masked, &mosaic, None),
            (
                "mask-high",
                mesh(),
                stock_color,
                BaseAlpha::Mask {
                    cutoff: 0.5_f32.next_up(),
                },
                &mosaic,
                None,
            ),
            ("mask-texture", mesh(), stock_color, masked, &solar, None),
            ("mask-box", floor(), stock_color, masked, &mosaic, None),
            (
                "mask-box-other",
                floor(),
                stock_color,
                masked,
                &mosaic,
                None,
            ),
            ("blended", mesh(), stock_color, blended, &mosaic, None),
            ("blend-box", floor(), stock_color, blended, &mosaic, None),
            ("skinned", skin(), stock_color, opaque, &mosaic, None),
            ("mask-skin", skin(), stock_color, masked, &mosaic, None),
        ] {
            let binding = author
                .base(
                    id,
                    None,
                    geometry,
                    AuthoredMaterial {
                        color,
                        alpha,
                        base_color_texture: Some(color_texture.clone()),
                        metallic_roughness_texture: metal,
                        normal_texture: None,
                    },
                )
                .unwrap();
            world.record_bases.push(binding);
        }
        let world =
            crate::test_content::from_document(&assets, Arc::new(world), &author.into_document());
        let index = SceneIndex::new(world);
        let origin = [-200., -96., 230.];
        let edge = cell_meters.get() as f32;
        let mut records = Vec::new();
        let mut expected: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for i in 0..260 {
            for (key, base, n, delta) in [
                ("normal", "sculpture", 260, [2., 0., 0.]),
                ("color", "tinted", 5, [2., 0., 0.]),
                ("texture", "other-paint", 2, [2., 0., 0.]),
                ("surface", "surfaced", 2, [2., 0., 0.]),
                ("mesh", "obelisk", 2, [2., 0., 0.]),
                ("x", "sculpture", 2, [edge, 0., 0.]),
                ("y", "sculpture", 3, [2., edge, 0.]),
                ("z", "sculpture", 1, [2., 0., edge]),
                ("primitive", "courtyard-floor", 2, [2., 0., 0.]),
                ("masked", "masked", 3, [2., 0., 0.]),
                ("mask-high", "mask-high", 2, [2., 0., 0.]),
                ("mask-texture", "mask-texture", 2, [2., 0., 0.]),
                ("mask-box", "mask-box", 5, [2., 0., 0.]),
                ("mask-box-other", "mask-box-other", 2, [2., 0., 0.]),
                ("blended", "blended", 3, [2., 0., 0.]),
                ("blend-box", "blend-box", 2, [2., 0., 0.]),
                ("skinned", "skinned", 3, [2., 0., 0.]),
                ("mask-skin", "mask-skin", 3, [2., 0., 0.]),
            ] {
                if i >= n {
                    continue;
                }
                expected.entry(key).or_default().push(records.len());
                records.push(Placement {
                    id: format!("{key}-{i}"),
                    base: base.to_string(),
                    marker: None,
                    origin: None,
                    pose: Pose {
                        translation: std::array::from_fn(|k| origin[k] + delta[k]),
                        rotation: Quat::from_rotation_y(i as f32 * 0.1).to_array(),
                    },
                });
            }
        }
        let placements = PreparedPlacements::new(records, &index.0, &index.2, false).unwrap();
        assert_eq!(placements.pose_bytes, 6 * 8 * 64 * 2);
        let stride = StaticMeshInstances::instance_stride();
        let build = |cap, model_page_budget| {
            BatchPlan::build(
                &placements,
                &index.0,
                &index.2,
                BatchSettings {
                    origin,
                    cell_meters,
                    capacity: cap,
                    forest_leaves: None,
                    model_page_budget,
                    model_page_pool: None,
                },
            )
        };
        for cap in [3, 255, 1024] {
            let plan = build(cap, None);
            let mut page_end = 0;
            let mut next_first = 0;
            let mut page_bytes = 0;
            let mut nonzero_first = false;
            for batch in &plan.groups {
                let range = batch.instances.instance_range();
                let count = batch.instances.page_instance_count();
                if range.start == 0 {
                    assert_eq!(next_first, page_end);
                    page_end = count;
                    page_bytes += u64::from(count) * stride;
                } else {
                    nonzero_first = true;
                    assert_eq!(range.start, next_first);
                    assert_eq!(count, page_end);
                }
                assert_eq!(range.end - range.start, batch.count);
                assert!(range.end <= page_end && page_end <= cap);
                next_first = range.end;
            }
            assert_eq!(page_end, next_first);
            assert_eq!(page_bytes, plan.reserved_bytes);
            if cap == 1024 {
                assert!(nonzero_first);
            } else {
                assert!(page_bytes > u64::from(cap) * stride);
            }
            let mut observed = vec![Vec::new(); plan.groups.len()];
            for (ordinal, group) in plan.by_ordinal.iter().enumerate() {
                if let Some(g) = *group {
                    observed[g].push(ordinal);
                    let batch = &plan.groups[g];
                    let p = &placements.records[ordinal];
                    let subject = placements.index.subject(ordinal);
                    let local = match batch.geometry {
                        BatchGeometry::Mesh(slot) => {
                            assert_eq!(subject.mesh, Some(slot));
                            index.0.meshes[slot].bounds
                        }
                        BatchGeometry::Primitive(slot) => {
                            assert!(subject.mesh.is_none());
                            assert_eq!(slot, index.2.bases[&p.base]);
                            let BaseGeometry::Primitive {
                                primitive: Primitive::Box { size },
                            } = index.0.render_bases()[slot].geometry
                            else {
                                panic!("fixture box");
                            };
                            Bounds {
                                min: size.map(|v| -v * 0.5),
                                max: size.map(|v| v * 0.5),
                            }
                        }
                    };
                    let affine = transform(p.pose).compute_affine();
                    for x in [local.min[0], local.max[0]] {
                        for y in [local.min[1], local.max[1]] {
                            for z in [local.min[2], local.max[2]] {
                                let point = affine.transform_point3(Vec3::new(x, y, z));
                                let center = Vec3::from(batch.bounds.center);
                                let half = Vec3::from(batch.bounds.half_extents);
                                assert!((point - center).abs().cmple(half).all());
                            }
                        }
                    }
                }
            }
            for (members, batch) in observed.iter().zip(&plan.groups) {
                assert_eq!(
                    (members.len(), members[0]),
                    (batch.count as usize, batch.first)
                );
            }
            let reference: Vec<_> = [
                "color",
                "normal",
                "y",
                "x",
                "surface",
                "texture",
                "mesh",
                "masked",
                "mask-texture",
                "mask-box",
                "mask-box-other",
                "mask-high",
            ]
            .into_iter()
            .flat_map(|key| expected[key].chunks(cap.min(256) as usize))
            .filter(|m| m.len() >= 2)
            .map(<[usize]>::to_vec)
            .collect();
            assert_eq!(observed, reference);
            let members = reference.iter().map(Vec::len).sum::<usize>();
            assert_eq!(plan.reserved_bytes, members as u64 * stride);
        }
        let memory = |limit| {
            let mut app = App::new();
            crate::memory::install(
                &mut app,
                crate::memory::Settings {
                    streaming_limit_bytes: std::num::NonZeroU64::new(limit),
                    ..default()
                },
            );
            let owner = app.world().resource::<crate::memory::Memory>().account(
                crate::memory::Consumer::StaticModel,
                crate::memory::BackingKind::Dedicated,
            );
            Arc::new(crate::memory::dedicated_render_budget(owner))
        };
        for plan in [
            build(0, None),
            build(1, None),
            build(256, Some(memory(2 * stride - 1))),
        ] {
            assert!(plan.groups.is_empty() && plan.by_ordinal.is_empty());
            assert_eq!(plan.reserved_bytes, 0);
        }
        let partial = build(256, Some(memory(5 * stride + 1)));
        assert_eq!(partial.reserved_bytes, 5 * stride);
        assert_eq!(partial.by_ordinal.iter().flatten().count(), 5);
        for &ordinal in &expected["color"] {
            assert_eq!(partial.by_ordinal[ordinal], Some(0));
        }
        assert_eq!(partial.groups.len(), 1);
        assert_eq!(partial.groups[0].instances.instance_range(), 0..5);
        assert_eq!(partial.groups[0].instances.page_instance_count(), 5);
    }
}
