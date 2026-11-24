//! A short stock-only comparison for a complete grazing color cut.

use std::sync::Mutex;

use bevy::{pbr::StaticMeshSourceReceipt, prelude::*, render::view::ExtractedView};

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
}

pub(super) struct Proof {
    pub(super) view: CameraStamp,
    probe: Mutex<Probe>,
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
    Observed(StaticMeshSourceReceipt),
    Rejected,
}

pub(super) enum Decision {
    NeedStock,
    KeepStock,
    Admit,
}

impl Proof {
    pub(super) fn new(view: CameraStamp) -> Self {
        Self {
            view,
            probe: Mutex::default(),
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
        if let Probe::Observed(stock) = *probe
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
                Probe::Observed(expected)
            } else {
                Probe::Missed(expected)
            };
        }
    }

    pub(super) fn verified_stock(&self) -> Option<StaticMeshSourceReceipt> {
        match *self.probe.lock().ok()? {
            Probe::Observed(stock) => Some(stock),
            _ => None,
        }
    }

    pub(super) fn rejected(&self) -> bool {
        self.probe
            .lock()
            .map_or(true, |probe| matches!(*probe, Probe::Rejected))
    }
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
        Proof::new(CameraStamp {
            world: Mat4::IDENTITY,
            clip: Mat4::IDENTITY,
            viewport: UVec4::ONE,
        })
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
