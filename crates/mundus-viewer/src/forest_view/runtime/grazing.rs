//! A short stock-only comparison for a complete grazing color cut.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use bevy::{
    camera::primitives::{Aabb, Frustum},
    math::Vec3A,
    pbr::{
        StaticMeshDeferredWork, StaticMeshPrimaryPacket, StaticMeshSourceReceipt,
        StaticMeshStockMotionSupport, StaticMeshStockSupportBlock, StaticMeshStockSupportEpoch,
        StaticMeshStockWorkItem,
    },
    prelude::*,
    render::view::ExtractedView,
};
use mundus_world::hlod::HlodLevel;

use super::PhaseCost;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct CameraStamp {
    world: Mat4,
    clip: Mat4,
    viewport: UVec4,
}

impl CameraStamp {
    pub(super) fn current(camera: &Camera, world: Mat4) -> Option<Self> {
        let physical = camera.physical_viewport_rect()?;
        let size = physical.size();
        let clip = camera.clip_from_view();
        (!camera.invert_culling && world.is_finite() && clip.is_finite() && size.min_element() > 0)
            .then_some(Self {
                world,
                clip,
                viewport: UVec4::new(physical.min.x, physical.min.y, size.x, size.y),
            })
    }

    pub(super) fn matches(self, view: &ExtractedView) -> bool {
        self.world == view.world_from_view.to_matrix()
            && self.clip == view.clip_from_view
            && self.viewport == view.viewport
    }

    pub(super) fn same_extent(self, other: Self) -> bool {
        self.viewport == other.viewport
    }
}

pub(super) struct Proof {
    pub(super) view: CameraStamp,
    stock_floor_required: bool,
    frustum: Frustum,
    probe: Mutex<Probe>,
    motion: Mutex<Motion>,
}

#[derive(Clone, Copy, Default)]
enum Probe {
    #[default]
    Empty,
    Awaiting {
        frame: u32,
        expected: StaticMeshSourceReceipt,
    },
    Missed(StaticMeshSourceReceipt),
    Observed {
        frame: u32,
        stock: StaticMeshSourceReceipt,
    },
    Rejected,
}

#[derive(Default)]
struct Motion {
    sampled: Option<(u32, MotionEpoch, Vec<StaticMeshStockWorkItem>)>,
    attempted: Option<MotionEpoch>,
    support: Option<Arc<StaticMeshStockMotionSupport>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct MotionEpoch {
    pub(super) render: StaticMeshStockSupportEpoch,
    pub(super) authored_stock: u64,
}

pub(super) enum Decision {
    NeedStock,
    KeepStock,
    Admit,
}

impl Proof {
    pub(super) fn new(view: CameraStamp, frustum: Frustum, stock_floor_required: bool) -> Self {
        Self {
            view,
            stock_floor_required,
            frustum,
            probe: Mutex::default(),
            motion: Mutex::default(),
        }
    }

    pub(super) fn check(
        &self,
        frame: u32,
        prepared: StaticMeshSourceReceipt,
        candidate: [PhaseCost; 2],
    ) -> Decision {
        let Ok(mut probe) = self.probe.lock() else {
            return Decision::KeepStock;
        };
        if matches!(*probe, Probe::Rejected) {
            return Decision::KeepStock;
        }
        if matches!(*probe, Probe::Missed(stock) if stock == prepared) {
            *probe = Probe::Rejected;
            return Decision::KeepStock;
        }
        if let Probe::Observed { stock, .. } = *probe
            && stock == prepared
        {
            if cheaper(candidate, stock) {
                return Decision::Admit;
            }
            *probe = Probe::Rejected;
            return Decision::KeepStock;
        }
        *probe = Probe::Awaiting {
            frame,
            expected: prepared,
        };
        Decision::NeedStock
    }

    pub(super) fn observe(&self, frame: u32, stock: Option<StaticMeshSourceReceipt>) {
        if let Ok(mut probe) = self.probe.lock()
            && let Probe::Awaiting {
                frame: sampled,
                expected,
            } = *probe
            && sampled == frame
        {
            *probe = if stock == Some(expected) {
                Probe::Observed {
                    frame,
                    stock: expected,
                }
            } else {
                Probe::Missed(expected)
            };
        }
    }

    pub(super) fn verified_stock(&self) -> Option<StaticMeshSourceReceipt> {
        match *self.probe.lock().ok()? {
            Probe::Observed { stock, .. } => Some(stock),
            _ => None,
        }
    }

    pub(super) fn allow_stationary_without_floor(&self) -> bool {
        if !self.stock_floor_required {
            return true;
        }
        // Hidden reflected nominations can choose a cheaper ordinary variant
        // even at the same authored pose.
        if let Ok(mut probe) = self.probe.lock() {
            *probe = Probe::Rejected;
        }
        false
    }

    pub(super) fn rejected(&self) -> bool {
        self.probe
            .lock()
            .map_or(true, |probe| matches!(*probe, Probe::Rejected))
    }

    pub(super) fn motion_support(
        &self,
        authored_stock: u64,
    ) -> Option<Arc<StaticMeshStockMotionSupport>> {
        let motion = self.motion.lock().ok()?;
        if motion.attempted?.authored_stock != authored_stock {
            return None;
        }
        motion.support.clone()
    }

    pub(super) fn invalidate_motion(&self) {
        if let Ok(mut motion) = self.motion.lock() {
            *motion = Motion::default();
        }
        if let Ok(mut probe) = self.probe.lock() {
            *probe = Probe::Empty;
        }
    }

    pub(super) fn sample_motion(
        &self,
        frame: u32,
        epoch: Option<MotionEpoch>,
        work: Vec<StaticMeshStockWorkItem>,
    ) {
        if let Ok(mut motion) = self.motion.lock() {
            motion.sampled = epoch.map(|epoch| (frame, epoch, work));
        }
    }

    pub(super) fn certify_motion(
        &self,
        packet: &StaticMeshPrimaryPacket,
        work: &[StaticMeshStockWorkItem],
        bounds: &BTreeMap<Entity, (Aabb, u64)>,
        proxy: [PhaseCost; 2],
        epoch: MotionEpoch,
    ) {
        let observed = self.probe.lock().ok().and_then(|probe| match *probe {
            Probe::Observed { frame, .. } => Some(frame),
            _ => None,
        });
        let Ok(mut motion) = self.motion.lock() else {
            return;
        };
        if motion.attempted == Some(epoch) {
            return;
        }
        // The actual stock submission and this frame's current preparation
        // must carry the very same ordered per-draw costs and source epoch.
        if !motion
            .sampled
            .as_ref()
            .is_some_and(|(frame, sampled, captured)| {
                Some(*frame) == observed && *sampled == epoch && captured == work
            })
        {
            return;
        }
        motion.sampled = None;
        motion.attempted = Some(epoch);
        let mut cells = BTreeMap::<[i64; 2], StaticMeshStockSupportBlock>::new();
        let width = HlodLevel::Cell128.width_meters() as f32;
        for draw in work {
            let Some(&(bound, authored_floor)) = bounds.get(&draw.entity.id()) else {
                continue;
            };
            let key = [bound.center.x, bound.center.z].map(|x| (x / width).floor() as i64);
            let cell = cells.entry(key).or_insert(StaticMeshStockSupportBlock {
                bounds: bound,
                work: [StaticMeshDeferredWork::default(); 2],
            });
            cell.bounds = Aabb::from_min_max(
                Vec3::from(cell.bounds.min().min(bound.min())),
                Vec3::from(cell.bounds.max().max(bound.max())),
            );
            let Some(cost) = cell.work.get_mut(draw.phase) else {
                return;
            };
            cost.commands = cost.commands.saturating_add(1);
            cost.indices = cost
                .indices
                .saturating_add(draw.indices.min(authored_floor));
        }
        let candidate = StaticMeshStockMotionSupport::new(
            packet,
            cells.into_values().collect(),
            proxy.map(|cost| StaticMeshDeferredWork {
                commands: u64::from(cost.commands),
                indices: cost.indices,
            }),
            epoch.render,
        );
        motion.support = candidate
            .filter(|support| support.proves(&self.frustum))
            .map(Arc::new);
    }
}

pub(super) fn source_world_bounds(local: &Aabb, transform: &GlobalTransform) -> Option<Aabb> {
    let transform = transform.affine();
    let center = transform.transform_point3a(local.center);
    let half = transform.matrix3.abs() * local.half_extents;
    if !center.is_finite() || !half.is_finite() || half.min_element() < 0. {
        return None;
    }
    let half_extents = half + (center.abs() + half + Vec3A::ONE) * (16. * f32::EPSILON);
    Some(Aabb {
        center,
        half_extents,
    })
}

fn cheaper(proxy: [PhaseCost; 2], stock: StaticMeshSourceReceipt) -> bool {
    let paired = proxy.into_iter().zip(2..4);
    paired.clone().all(|(cost, phase)| {
        cost.commands <= stock.draws[phase] && cost.indices <= stock.index_references[phase]
    }) && paired
        .into_iter()
        .any(|(cost, phase)| cost.indices < stock.index_references[phase])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proof() -> Proof {
        proof_with_floor(false)
    }

    fn proof_with_floor(stock_floor_required: bool) -> Proof {
        Proof::new(
            CameraStamp {
                world: Mat4::IDENTITY,
                clip: Mat4::IDENTITY,
                viewport: UVec4::ONE,
            },
            Frustum::default(),
            stock_floor_required,
        )
    }

    fn stock() -> StaticMeshSourceReceipt {
        StaticMeshSourceReceipt {
            draws: [0, 0, 2, 2, 0, 0],
            instances: [0, 0, 10, 10, 0, 0],
            index_references: [0, 0, 1200, 900, 0, 0],
        }
    }

    fn proxy() -> [PhaseCost; 2] {
        [
            PhaseCost {
                commands: 1,
                instances: 12,
                indices: 500,
            },
            PhaseCost {
                commands: 2,
                instances: 12,
                indices: 800,
            },
        ]
    }

    #[test]
    fn estimates_and_stale_receipts_keep_stock_until_the_exact_draw_is_observed() {
        let gate = proof();
        let expected = stock();
        assert!(matches!(
            gate.check(10, expected, proxy()),
            Decision::NeedStock
        ));
        gate.observe(9, Some(expected));
        assert!(matches!(
            gate.check(11, expected, proxy()),
            Decision::NeedStock
        ));
        gate.observe(11, Some(expected));
        assert!(matches!(gate.check(12, expected, proxy()), Decision::Admit));
        let mut wrong = expected;
        wrong.index_references[3] -= 1;
        assert!(matches!(
            gate.check(13, wrong, proxy()),
            Decision::NeedStock
        ));
        gate.observe(13, Some(expected));
        assert!(matches!(
            gate.check(14, wrong, proxy()),
            Decision::KeepStock
        ));
        assert!(gate.rejected());
    }

    #[test]
    fn mirror_with_asset_lods_needs_the_floor_even_at_the_measured_pose() {
        let gate = proof_with_floor(true);
        let expected = stock();
        assert!(matches!(
            gate.check(4, expected, proxy()),
            Decision::NeedStock
        ));
        gate.observe(4, Some(expected));
        assert!(matches!(gate.check(5, expected, proxy()), Decision::Admit));
        assert!(!gate.allow_stationary_without_floor());
        assert!(gate.rejected());
        assert!(proof().allow_stationary_without_floor());
    }

    #[test]
    fn saving_opaque_indices_cannot_hide_more_mask_work() {
        let mut cost = proxy();
        let mut gate = proof();
        let expected = stock();
        cost[1].indices = 901;
        assert!(matches!(gate.check(4, expected, cost), Decision::NeedStock));
        gate.observe(4, Some(expected));
        assert!(matches!(gate.check(5, expected, cost), Decision::KeepStock));
        assert!(gate.rejected());
        gate = proof();
        cost[1].indices = 800;
        cost[1].commands = 3;
        assert!(!cheaper(cost, expected));
        assert!(!gate.rejected());
    }
}
