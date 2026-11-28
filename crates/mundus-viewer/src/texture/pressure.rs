use std::{
    cmp::Reverse,
    ops::Bound::{Excluded, Unbounded},
};

use super::{
    Admission, AdmissionLimits, Allocation, Demand, Entity, Image, MIN_TERMINAL_BYTES,
    StagingPurpose, StaleReason, TextureStream,
};
use bevy::asset::AssetId;
use mundus_world::TextureLayout;

// Bound the work per update while still allowing every resident slot to compete.
const RESIDENTS_PER_UPDATE: usize = 128;

#[derive(Clone, Copy)]
pub(super) struct PressureReplacement {
    incumbent: AssetId<Image>,
    room: Option<(Entity, u64)>,
    main: bool,
}

impl PressureReplacement {
    pub(super) fn is_current(
        self,
        room: Option<(Entity, u64)>,
        demand: Option<&Demand>,
        old: Option<&Allocation>,
    ) -> bool {
        self.stale_reason(room, demand, old).is_none()
    }

    pub(super) fn stale_reason(
        self,
        room: Option<(Entity, u64)>,
        demand: Option<&Demand>,
        old: Option<&Allocation>,
    ) -> Option<StaleReason> {
        if room != self.room {
            return Some(StaleReason::ReplacementRoomChanged);
        }
        if demand.is_none_or(|d| d.main.is_some() != self.main) {
            return Some(StaleReason::ReplacementRoleChanged);
        }
        let Some(old) = old.filter(|a| a.image.id() == self.incumbent) else {
            return Some(StaleReason::ReplacementIncumbentChanged);
        };
        (!old.authored_bytes_current).then_some(StaleReason::ReplacementBytesChanged)
    }
}

struct Candidate {
    slot: usize,
    requested: u32,
    replacement: PressureReplacement,
    pixels: u32,
    saved: u64,
    admission: Admission,
}

impl Candidate {
    fn priority(&self) -> (bool, u32) {
        (self.replacement.main, self.pixels)
    }

    fn rank(&self) -> ((bool, u32), Reverse<u64>, u64, usize) {
        (
            self.priority(),
            Reverse(self.saved),
            self.admission.read_bound,
            self.slot,
        )
    }
}

#[derive(Default)]
pub(super) struct PressureScan {
    after: Option<usize>,
    best: Option<Candidate>,
    skipped: Option<usize>,
    exhausted_headroom: Option<(u64, u64)>,
}

impl PressureScan {
    pub(super) fn in_progress(&self) -> bool {
        self.after.is_some()
    }

    pub(super) fn rescan(&mut self) {
        self.exhausted_headroom = None;
    }
}

fn admit_replacement(
    layout: TextureLayout,
    first_mip: u32,
    old_bytes: u64,
    pressure: u64,
    headroom: u64,
    limits: AdmissionLimits<'_>,
) -> Option<Admission> {
    let terminal = layout.tail(layout.mip_count() - 1)?;
    let max_saving = old_bytes.checked_sub(terminal.range.end - terminal.range.start)?;
    let target = headroom.min(old_bytes - pressure.min(max_saving));
    limits
        .tails(layout, first_mip)
        .filter(|a| a.payload <= target && a.payload < old_bytes)
        .find_map(|a| limits.stage(layout, a, StagingPurpose::Replacement))
}

impl TextureStream {
    pub(super) fn schedule_pressure_replacement(&mut self) -> bool {
        let Some(account) = &self.memory else {
            return false;
        };
        let pressure = account.pressure();
        if pressure == 0 || self.has_memory_standby() {
            self.pressure_scan = PressureScan::default();
            return false;
        }
        let headroom = account.replacement_headroom();
        let host_headroom = account.host_headroom(0, true);
        if headroom < MIN_TERMINAL_BYTES || host_headroom < MIN_TERMINAL_BYTES {
            self.pressure_scan = PressureScan::default();
            return false;
        }

        let scan = &mut self.pressure_scan;
        if scan
            .exhausted_headroom
            .is_some_and(|(gpu, host)| headroom <= gpu && host_headroom <= host)
        {
            return false;
        }
        if let Some(best) = &scan.best {
            let demand = self.demands.get(&best.slot);
            let old = self.resident.get(&best.slot);
            if demand.and_then(|d| d.requested()) != Some(best.requested)
                || !best.replacement.is_current(self.demand_room, demand, old)
                || best.admission.payload > headroom
                || best.admission.staging.as_ref().is_none_or(|staged| {
                    staged.host_peak > account.host_headroom(best.admission.payload, true)
                })
            {
                scan.skipped = Some(best.slot);
                scan.best = None;
            }
        }

        let limits = AdmissionLimits {
            read_bytes: self.budgets.read_bytes,
            device_dimension: self.device_dimension,
            staging: Some((account, self.row_pitch)),
        };
        let start = scan.after.map_or(Unbounded, Excluded);
        let mut residents = self.resident.range((start, Unbounded));
        for (&slot, old) in residents.by_ref().take(RESIDENTS_PER_UPDATE) {
            scan.after = Some(slot);
            if Some(slot) == scan.skipped
                || old.tier.terminal
                || old.memory.is_none()
                || !old.authored_bytes_current
            {
                continue;
            }
            let Some(demand) = self.demands.get(&slot) else {
                continue;
            };
            let Some(requested) = demand.requested() else {
                continue;
            };
            let main = demand.main.is_some();
            if scan
                .best
                .as_ref()
                .is_some_and(|best| best.priority() < (main, demand.pixels))
            {
                continue;
            }
            let Some(admission) = admit_replacement(
                self.metadata[slot].layout,
                requested.max(old.tier.mip + 1),
                old.tier.bytes,
                pressure,
                headroom,
                limits,
            ) else {
                continue;
            };
            let candidate = Candidate {
                slot,
                requested,
                replacement: PressureReplacement {
                    incumbent: old.image.id(),
                    room: self.demand_room,
                    main,
                },
                pixels: demand.pixels,
                saved: old.tier.bytes - admission.payload,
                admission,
            };
            if scan
                .best
                .as_ref()
                .is_none_or(|best| candidate.rank() < best.rank())
            {
                scan.best = Some(candidate);
            }
        }
        if residents.next().is_some() {
            return false;
        }
        let completed = std::mem::take(scan);
        let Some(candidate) = completed.best else {
            if completed.skipped.is_none() {
                scan.exhausted_headroom = Some((headroom, host_headroom));
            }
            return false;
        };
        let old = &self.resident[&candidate.slot];
        let incumbent = old.memory.as_ref().expect("candidate resident lease");
        let staged = candidate
            .admission
            .staging
            .as_ref()
            .expect("managed admission stages bytes");
        let Some(memory) = account.reserve_replacement_staged(
            candidate.admission.payload,
            staged.host_peak,
            staged.upload,
            incumbent,
        ) else {
            self.pressure_scan.skipped = Some(candidate.slot);
            return false;
        };
        self.start_read(
            candidate.slot,
            candidate.requested,
            candidate.admission,
            Some(memory),
            Some(candidate.replacement),
        );
        true
    }
}
