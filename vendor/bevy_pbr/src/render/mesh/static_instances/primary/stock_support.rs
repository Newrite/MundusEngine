//! Compact stock-work bounds for whole, hardware-clipped color cuts.

use super::{Membership, StaticMeshPrimaryPacket};
use bevy_camera::primitives::{Aabb, Frustum};
use bevy_math::{Vec3, Vec3A};
use std::sync::{Arc, Weak};

/// Opaque and mask work never pay for one another.
#[derive(Clone, Copy, Debug, Default)]
pub struct StaticMeshDeferredWork {
    pub commands: u64,
    pub indices: u64,
}

impl StaticMeshDeferredWork {
    fn add(self, other: Self) -> Self {
        Self {
            commands: self.commands.saturating_add(other.commands),
            indices: self.indices.saturating_add(other.indices),
        }
    }
}

/// Union of complete independently verified ordinary draw bounds in one block.
pub struct StaticMeshStockSupportBlock {
    pub bounds: Aabb,
    pub work: [StaticMeshDeferredWork; 2],
}

/// Scope-local source/asset values captured by the renderer at preparation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticMeshStockSupportEpoch {
    pub(super) source: u64,
    pub(super) assets: [usize; 5],
}

struct Node {
    bounds: Aabb,
    work: [StaticMeshDeferredWork; 2],
    children: Option<[usize; 2]>,
}

/// Immutable support for a single exact physical source owner. Validating a
/// new camera pose walks only conservative blocks, never original entities.
pub struct StaticMeshStockMotionSupport {
    packet: Weak<Membership>,
    nodes: Box<[Node]>,
    proxy: [StaticMeshDeferredWork; 2],
    epoch: StaticMeshStockSupportEpoch,
}

impl PartialEq for StaticMeshStockMotionSupport {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl StaticMeshStockMotionSupport {
    pub fn new(
        packet: &StaticMeshPrimaryPacket,
        mut blocks: Vec<StaticMeshStockSupportBlock>,
        proxy: [StaticMeshDeferredWork; 2],
        epoch: StaticMeshStockSupportEpoch,
    ) -> Option<Self> {
        if blocks.is_empty()
            || blocks.iter().any(|block| {
                !block.bounds.center.is_finite()
                    || !block.bounds.half_extents.is_finite()
                    || block.bounds.half_extents.min_element() < 0.0
            })
        {
            return None;
        }
        let mut nodes = Vec::with_capacity(blocks.len().checked_mul(2)?.checked_sub(1)?);
        build(&mut nodes, &mut blocks)?;
        Some(Self {
            packet: Arc::downgrade(&packet.0),
            nodes: nodes.into_boxed_slice(),
            proxy,
            epoch,
        })
    }

    pub(super) fn owns(&self, packet: &StaticMeshPrimaryPacket) -> bool {
        self.packet.ptr_eq(&Arc::downgrade(&packet.0))
    }

    pub(super) fn current(&self, epoch: StaticMeshStockSupportEpoch) -> bool {
        self.epoch == epoch
    }

    pub fn proves(&self, frustum: &Frustum) -> bool {
        // A bounded rejection may undercount. No out-of-budget node can
        // contribute work. Depth is bounded by the balanced construction.
        let mut stack = [0usize; usize::BITS as usize];
        let mut next: usize = 1;
        let mut work = [StaticMeshDeferredWork::default(); 2];
        for _ in 0..96 {
            let Some(last) = next.checked_sub(1) else {
                break;
            };
            next = last;
            let node = &self.nodes[stack[last]];
            if frustum.contains_aabb_identity(&node.bounds) {
                work = [work[0].add(node.work[0]), work[1].add(node.work[1])];
                if covers(work, self.proxy) {
                    return true;
                }
            } else if let Some(children) = node.children
                && frustum.intersects_obb_identity(&node.bounds)
            {
                let Some(slots) = stack.get_mut(next..next + 2) else {
                    break;
                };
                slots.copy_from_slice(&children);
                next += 2;
            }
        }
        false
    }
}

fn covers(stock: [StaticMeshDeferredWork; 2], proxy: [StaticMeshDeferredWork; 2]) -> bool {
    stock
        .iter()
        .zip(proxy)
        .all(|(old, new)| old.commands >= new.commands && old.indices >= new.indices)
        && stock
            .iter()
            .zip(proxy)
            .any(|(old, new)| old.indices > new.indices)
}

fn build(nodes: &mut Vec<Node>, blocks: &mut [StaticMeshStockSupportBlock]) -> Option<usize> {
    let first = blocks.first()?;
    let mut lo = first.bounds.min();
    let mut hi = first.bounds.max();
    let mut work = [StaticMeshDeferredWork::default(); 2];
    for block in blocks.iter() {
        lo = lo.min(block.bounds.min());
        hi = hi.max(block.bounds.max());
        work = [work[0].add(block.work[0]), work[1].add(block.work[1])];
    }
    let mut bounds = Aabb::from_min_max(Vec3::from(lo), Vec3::from(hi));
    bounds.half_extents +=
        (bounds.center.abs() + bounds.half_extents + Vec3A::ONE) * (16.0 * f32::EPSILON);
    if !bounds.half_extents.is_finite() {
        return None;
    }
    let id = nodes.len();
    nodes.push(Node {
        bounds,
        work,
        children: None,
    });
    if blocks.len() > 1 {
        let extent = hi - lo;
        let axis = if extent.x >= extent.z { 0 } else { 2 };
        let middle = blocks.len() / 2;
        blocks.select_nth_unstable_by(middle, |a, b| {
            a.bounds.center[axis].total_cmp(&b.bounds.center[axis])
        });
        let (left, right) = blocks.split_at_mut(middle);
        let left = build(nodes, left)?;
        let right = build(nodes, right)?;
        nodes[id].children = Some([left, right]);
    }
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_math::Mat4;
    use bevy_shape::ViewFrustum;

    fn support() -> StaticMeshStockMotionSupport {
        let mut blocks = [
            StaticMeshStockSupportBlock {
                bounds: Aabb::from_min_max(
                    Vec3::new(-0.70, -0.15, 0.32),
                    Vec3::new(-0.55, 0.15, 0.42),
                ),
                work: [StaticMeshDeferredWork {
                    commands: 10,
                    indices: 500,
                }; 2],
            },
            StaticMeshStockSupportBlock {
                bounds: Aabb::from_min_max(
                    Vec3::new(0.65, -0.15, 0.32),
                    Vec3::new(0.85, 0.15, 0.42),
                ),
                work: [StaticMeshDeferredWork {
                    commands: 4,
                    indices: 200,
                }; 2],
            },
        ];
        let mut nodes = Vec::new();
        build(&mut nodes, &mut blocks).unwrap();
        StaticMeshStockMotionSupport {
            packet: Weak::new(),
            nodes: nodes.into_boxed_slice(),
            proxy: [StaticMeshDeferredWork {
                commands: 5,
                indices: 300,
            }; 2],
            epoch: StaticMeshStockSupportEpoch {
                source: 0,
                assets: [0; 5],
            },
        }
    }

    fn view(shift: Vec3) -> Frustum {
        Frustum(ViewFrustum::from_clip_from_world(&Mat4::from_translation(
            shift,
        )))
    }

    #[test]
    fn moving_view_keeps_complete_support_at_the_side_boundary() {
        let support = support();
        assert!(support.proves(&view(Vec3::ZERO)));
        assert!(support.proves(&view(Vec3::new(0.65, 0., 0.))));
        assert!(!support.proves(&view(Vec3::new(-0.42, 0., 0.))));
    }

    #[test]
    fn near_plane_touching_blocks_cannot_spend_ordinary_work() {
        assert!(!support().proves(&view(Vec3::new(0., 0., -0.36))));
    }
}
