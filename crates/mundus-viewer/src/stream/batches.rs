use std::num::NonZeroU32;

use super::AlphaKey;
use crate::{ModelSlots, texture::SubjectBounds, transform};
use bevy::{
    camera::primitives::Aabb,
    math::{Affine3A, DVec3},
    pbr::StaticMeshInstances,
    prelude::*,
};
use mundus_world::{BaseAlpha, BaseGeometry, Bounds, Placement, WorldIndex};

#[derive(Default)]
pub(crate) struct BatchPlan {
    pub(super) groups: Vec<Batch>,
    pub(super) by_ordinal: Vec<Option<usize>>,
    pub(super) reserved_bytes: u64,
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
    fn local_bounds(self, world: &WorldIndex) -> Bounds {
        match self {
            Self::Mesh(slot) => world.meshes[slot].bounds,
            Self::Primitive(slot) => {
                let BaseGeometry::Primitive { primitive } = &world.base_objects[slot].geometry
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
    texture: Option<usize>,
    cell: [i64; 3],
}

impl BatchPlan {
    pub(crate) fn build(
        records: &[Placement],
        world: &WorldIndex,
        slots: &ModelSlots,
        origin: [f32; 3],
        cell_meters: NonZeroU32,
        device_capacity: u32,
        bytes: u64,
    ) -> Self {
        let mut plan = Self::default();
        let stride = StaticMeshInstances::instance_stride();
        let capacity = device_capacity.min(256) as usize;
        if capacity < 2 || bytes / stride < 2 {
            return plan;
        }
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.worker.static_mesh_batches").entered();
        let cell_meters = f64::from(cell_meters.get());
        let mut candidates = Vec::new();
        for (ordinal, p) in records.iter().enumerate() {
            let base_slot = slots.bases[&p.base];
            let base = &world.base_objects[base_slot];
            let alpha = match base.alpha {
                BaseAlpha::Opaque {} => AlphaKey::Opaque,
                BaseAlpha::Mask { cutoff } => AlphaKey::Mask(cutoff.to_bits()),
                BaseAlpha::Blend { .. } => continue,
            };
            let geometry = match &base.geometry {
                BaseGeometry::Mesh { mesh } => {
                    let slot = slots.meshes[mesh];
                    if world.meshes[slot].skin.is_some() {
                        continue;
                    }
                    BatchGeometry::Mesh(slot)
                }
                BaseGeometry::Primitive { .. } if matches!(alpha, AlphaKey::Mask(_)) => {
                    BatchGeometry::Primitive(base_slot)
                }
                _ => continue,
            };
            let cell = std::array::from_fn(|i| {
                ((f64::from(p.pose.translation[i]) - f64::from(origin[i])) / cell_meters).floor()
            });
            // At this scale adjacent integer cells cease to be distinguishable in f64.
            if cell
                .iter()
                .any(|x| !x.is_finite() || x.abs() >= (1u64 << 52) as f64)
            {
                continue;
            }
            candidates.push((
                Key {
                    alpha,
                    geometry,
                    color: base.color.map(f32::to_bits),
                    texture: base
                        .base_color_texture
                        .as_ref()
                        .map(|id| slots.textures[id]),
                    cell: cell.map(|x| x as i64),
                },
                ordinal,
            ));
        }
        // The ordinal tie-break preserves authored order inside each draw.
        candidates.sort_unstable();
        'runs: for run in candidates.chunk_by(|a, b| a.0 == b.0) {
            for chunk in run.chunks(capacity) {
                let available = (bytes - plan.reserved_bytes) / stride;
                let count = available.min(chunk.len() as u64) as usize;
                if available < 2 {
                    break 'runs;
                }
                if count < 2 {
                    continue;
                }
                let chunk = &chunk[..count];
                let poses: Vec<_> = chunk
                    .iter()
                    .map(|(_, i)| transform(records[*i].pose).compute_affine())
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
                    plan.by_ordinal.resize(records.len(), None);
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
        }
        StaticMeshInstances::assign_pages(
            plan.groups.iter_mut().map(|group| &mut group.instances),
            device_capacity,
        );
        plan
    }

    pub(crate) fn into_ordinals(self) -> Vec<Option<usize>> {
        self.by_ordinal
    }
}

// Bound the same affine rows that the renderer uploads. For each coordinate the
// absolute sum bounds rounding in the three f32 products and three additions.
fn union_bounds(poses: &[Affine3A], local: Bounds) -> Option<(Aabb, Vec3)> {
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
    use crate::{
        SceneIndex, config::DEFAULT_STATIC_MESH_BATCH_CELL_METERS, stream::PreparedPlacements,
    };
    use mundus_world::{Pose, Primitive};
    use std::{collections::BTreeMap, sync::Arc};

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
        let mut world = WorldIndex::from_bytes(include_bytes!(
            "../../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let sculpture = world
            .base_objects
            .iter()
            .find(|b| b.id == "sculpture")
            .unwrap()
            .clone();
        let mut tinted = sculpture.clone();
        tinted.id = "tinted".into();
        tinted.color[0] = 0.125;
        let mut painted = sculpture.clone();
        painted.id = "other-paint".into();
        painted.base_color_texture = Some(
            world
                .textures
                .iter()
                .find(|t| Some(&t.id) != sculpture.base_color_texture.as_ref())
                .unwrap()
                .id
                .clone(),
        );
        let mut masked = sculpture.clone();
        masked.id = "masked".into();
        masked.alpha = BaseAlpha::Mask { cutoff: 0.5 };
        let mut masked_high = masked.clone();
        masked_high.id = "mask-high".into();
        masked_high.alpha = BaseAlpha::Mask {
            cutoff: 0.5_f32.next_up(),
        };
        let mut masked_painted = masked.clone();
        masked_painted.id = "mask-texture".into();
        masked_painted.base_color_texture = painted.base_color_texture.clone();
        let mut masked_box = masked.clone();
        masked_box.id = "mask-box".into();
        masked_box.geometry = world
            .base_objects
            .iter()
            .find(|b| b.id == "courtyard-floor")
            .unwrap()
            .geometry
            .clone();
        let mut masked_other_box = masked_box.clone();
        masked_other_box.id = "mask-box-other".into();
        let mut blended = sculpture.clone();
        blended.id = "blended".into();
        blended.alpha = BaseAlpha::Blend { opacity: 1.0 };
        let mut blended_box = masked_box.clone();
        blended_box.id = "blend-box".into();
        blended_box.alpha = blended.alpha;
        let mut skinned = sculpture.clone();
        skinned.id = "skinned".into();
        skinned.geometry = mundus_world::BaseGeometry::Mesh {
            mesh: "weighted".into(),
        };
        let mut masked_skinned = skinned.clone();
        masked_skinned.id = "mask-skin".into();
        masked_skinned.alpha = masked.alpha;
        let mut weighted = world.meshes[0].clone();
        weighted.id = "weighted".into();
        weighted.lods.truncate(1);
        weighted.skin = Some(mundus_world::SkinLayout {
            palette_translation_bound: 1.0,
            joint_count: 5,
            rig_bytes: 32,
        });
        world.meshes.push(weighted);
        world.base_objects.extend([
            tinted,
            painted,
            masked,
            masked_high,
            masked_painted,
            masked_box,
            masked_other_box,
            blended,
            blended_box,
            skinned,
            masked_skinned,
        ]);
        let index = SceneIndex::new(Arc::new(world));
        let origin = [-200., -96., 230.];
        let edge = cell_meters.get() as f32;
        let mut records = Vec::new();
        let mut expected: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for i in 0..260 {
            for (key, base, n, delta) in [
                ("normal", "sculpture", 260, [2., 0., 0.]),
                ("color", "tinted", 5, [2., 0., 0.]),
                ("texture", "other-paint", 2, [2., 0., 0.]),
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
        let build = |cap, bytes| {
            BatchPlan::build(
                &placements.records,
                &index.0,
                &index.2,
                origin,
                cell_meters,
                cap,
                bytes,
            )
        };
        for cap in [3, 255, 1024] {
            let plan = build(cap, u64::MAX);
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
                            } = index.0.base_objects[slot].geometry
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
        for (cap, bytes) in [(0, u64::MAX), (1, u64::MAX), (256, 2 * stride - 1)] {
            let plan = build(cap, bytes);
            assert!(plan.groups.is_empty() && plan.by_ordinal.is_empty());
            assert_eq!(plan.reserved_bytes, 0);
        }
        let partial = build(256, 2 * stride + 1);
        assert_eq!(partial.reserved_bytes, 2 * stride);
        assert_eq!(partial.by_ordinal.iter().flatten().count(), 2);
        for &ordinal in &expected["color"][..2] {
            assert_eq!(partial.by_ordinal[ordinal], Some(0));
        }
        assert_eq!(partial.groups.len(), 1);
        assert_eq!(partial.groups[0].instances.instance_range(), 0..2);
        assert_eq!(partial.groups[0].instances.page_instance_count(), 2);
    }
}
