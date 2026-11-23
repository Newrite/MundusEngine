//! Frame-local traversal of direct unbatchable items prepared by GPU preprocessing.

use super::{
    BinnedPhaseItem, BinnedRenderPhase, BinnedRenderPhaseBatchSets, DrawError, DrawFunctions,
    PhaseItemExtraIndex, PreparedBinnedItemKind, TrackedRenderPass,
};
use crate::sync_world::MainEntity;
use bevy_ecs::prelude::*;
use bevy_log::debug;
use bevy_platform::{
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};
use core::{mem::size_of, ops::ControlFlow, time::Duration};

#[derive(Clone, Copy)]
struct DirectItem {
    entity: (Entity, MainEntity),
    bin: u32,
    output: u32,
}

static NEXT_CAPTURE: AtomicU64 = AtomicU64::new(1);

pub(crate) struct DirectCapture<K> {
    generation: u64,
    request: Option<(u32, Duration, usize)>,
    ready: Option<(u32, Duration)>,
    meshes: Vec<K>,
    items: Vec<DirectItem>,
    candidates: Vec<u32>,
}

impl<K: Ord> DirectCapture<K> {
    pub(crate) fn begin(&mut self, total: usize) -> Option<Instant> {
        let (frame, _, limit) = self.request?;
        let started = Instant::now();
        let item_bytes = size_of::<DirectItem>() + size_of::<u32>();
        if total > limit / item_bytes
            || u32::try_from(total).is_err()
            || self.items.try_reserve_exact(total).is_err()
            || self.candidates.try_reserve_exact(total).is_err()
            || self.bytes() > limit
        {
            debug!(
                frame,
                total,
                byte_limit = limit,
                "direct phase capture exceeded its memory allowance"
            );
            self.invalidate();
            self.items = Vec::new();
            self.candidates = Vec::new();
            return None;
        }
        Some(started)
    }

    pub(crate) fn matches(&self, key: &K) -> bool {
        self.meshes.binary_search(key).is_ok()
    }

    pub(crate) fn assign(
        &mut self,
        started: Instant,
        bin: usize,
        entity: (Entity, MainEntity),
        output: u32,
        candidate: bool,
    ) {
        let Some((frame, allowance, _)) = self.request else {
            return;
        };
        if started.elapsed() >= allowance {
            debug!(
                frame,
                captured = self.items.len(),
                allowance_us = allowance.as_micros() as u64,
                elapsed_us = started.elapsed().as_micros() as u64,
                "direct phase capture exceeded its time allowance"
            );
            self.invalidate();
            return;
        }
        if candidate {
            self.candidates.push(self.items.len() as u32);
        }
        self.items.push(DirectItem {
            entity,
            bin: bin as u32,
            output,
        });
    }

    pub(crate) fn finish(&mut self, started: Instant, total: usize) {
        let elapsed = started.elapsed();
        self.ready = self.request.take().and_then(|(frame, allowance, _)| {
            let ready = elapsed < allowance && self.items.len() == total;
            if !ready {
                debug!(
                    frame,
                    assigned = self.items.len(),
                    total,
                    elapsed_us = elapsed.as_micros() as u64,
                    "direct phase capture did not seal"
                );
            }
            ready.then_some((frame, elapsed))
        });
    }

    pub(crate) fn missing_output(&mut self) {
        if let Some((frame, _, _)) = self.request {
            debug!(
                frame,
                assigned = self.items.len(),
                "direct phase capture rejected a missing input index"
            );
            self.invalidate();
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.request = None;
        self.ready = None;
    }

    fn bytes(&self) -> usize {
        self.items.capacity() * size_of::<DirectItem>()
            + self.candidates.capacity() * size_of::<u32>()
            + self.meshes.capacity() * size_of::<K>()
    }
}

/// Current preprocessing witness. Ordinals address the unbatchable part of
/// the phase only, in stock order. Batchable and custom items stay retained.
pub struct PreparedDirectCapture<'a, BPI: BinnedPhaseItem> {
    phase: &'a BinnedRenderPhase<BPI>,
    capture: &'a DirectCapture<BPI::BinKey>,
    batchables: usize,
    total: usize,
    elapsed: Duration,
}

impl<BPI: BinnedPhaseItem> BinnedRenderPhase<BPI> {
    /// Opt in after queue/sort and before GPU preprocessing for this view only.
    pub fn request_direct_capture(
        &mut self,
        frame: u32,
        mut bins: Vec<BPI::BinKey>,
        time: Duration,
        bytes: usize,
    ) {
        bins.sort_unstable();
        bins.dedup();
        if self
            .direct_capture
            .as_ref()
            .is_some_and(|capture| capture.bytes() > bytes)
        {
            self.release_direct_capture();
        }
        let capture = self.direct_capture.get_or_insert_with(|| {
            Box::new(DirectCapture {
                generation: 0,
                request: None,
                ready: None,
                meshes: Vec::new(),
                items: Vec::new(),
                candidates: Vec::new(),
            })
        });
        capture.items.clear();
        capture.candidates.clear();
        capture.ready = None;
        capture.generation = NEXT_CAPTURE.fetch_add(1, Ordering::Relaxed);
        capture.request = Some((frame, time, bytes));
        capture.meshes = bins;
    }

    pub fn release_direct_capture(&mut self) {
        self.direct_capture = None;
    }

    pub(crate) fn invalidate_direct_capture(&mut self) {
        if let Some(capture) = &mut self.direct_capture {
            capture.invalidate();
        }
    }

    pub fn prepared_direct_capture(&self, frame: u32) -> Option<PreparedDirectCapture<'_, BPI>> {
        let capture = self.direct_capture.as_deref()?;
        let (prepared_frame, elapsed) = capture.ready?;
        if frame != prepared_frame || !self.multidrawable_meshes.is_empty() {
            return None;
        }
        let BinnedRenderPhaseBatchSets::Direct(batches) = &self.batch_sets else {
            return None;
        };
        if batches.len() != self.batchable_meshes.len() {
            return None;
        }
        let batchables = batches.len();
        let total = batchables
            + capture.items.len()
            + self
                .non_mesh_items
                .values()
                .map(|bin| bin.entities.len())
                .sum::<usize>();
        Some(PreparedDirectCapture {
            phase: self,
            capture,
            batchables,
            total,
            elapsed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending() -> DirectCapture<u8> {
        DirectCapture {
            generation: 7,
            request: Some((12, Duration::from_secs(1), 4096)),
            ready: None,
            meshes: vec![2],
            items: Vec::new(),
            candidates: Vec::new(),
        }
    }

    #[test]
    fn direct_capture_keeps_producer_order_and_requires_all_output_slots() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        let mut capture = pending();
        let time = capture.begin(2).unwrap();
        capture.assign(time, 0, (a, a.into()), 27, false);
        capture.assign(time, 1, (b, b.into()), 28, true);
        capture.finish(time, 2);
        assert_eq!(capture.ready.unwrap().0, 12);
        assert_eq!(capture.candidates, [1]);
        assert_eq!(capture.items[0].output, 27);
        assert_eq!(capture.items[1].output, 28);
        capture.invalidate();
        assert!(capture.ready.is_none());

        let mut missing = pending();
        let time = missing.begin(2).unwrap();
        missing.assign(time, 0, (a, a.into()), 27, false);
        missing.finish(time, 2);
        assert!(missing.ready.is_none());
    }
}

impl<'a, BPI: BinnedPhaseItem> PreparedDirectCapture<'a, BPI> {
    pub fn generation(&self) -> u64 {
        self.capture.generation
    }
    pub fn phase_items(&self) -> usize {
        self.total
    }
    pub fn allocation_bytes(&self) -> usize {
        self.capture.bytes()
    }
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }

    /// Provisional matches from the selected bins in current prepared order.
    /// The caller still owns material, membership and physical bind validation.
    pub fn candidates(&self) -> impl Iterator<Item = u32> + '_ {
        self.capture.candidates.iter().copied()
    }

    pub fn entity(&self, index: u32) -> Option<MainEntity> {
        Some(self.capture.items.get(index as usize)?.entity.1)
    }

    pub fn item(&self, index: u32) -> Option<BPI> {
        let item = self.capture.items.get(index as usize)?;
        let ((batch, bin), _) = self.phase.unbatchable_meshes.get_index(item.bin as usize)?;
        Some(BPI::new(
            batch.clone(),
            bin.clone(),
            item.entity,
            item.output..item.output + 1,
            PhaseItemExtraIndex::None,
        ))
    }

    /// Draw the complementary prepared spans with the normal registered tuples.
    /// `omitted` is the sorted exact set revalidated by the owning renderer.
    pub fn render_retained<'w>(
        &self,
        world: &'w World,
        pass: &mut TrackedRenderPass<'w>,
        view: Entity,
        omitted: &[u32],
        mut keep_going: impl FnMut(usize, &BPI, PreparedBinnedItemKind) -> bool,
    ) -> Result<bool, DrawError>
    where
        'a: 'w,
    {
        let count = self.capture.items.len() as u32;
        if omitted.last().is_some_and(|&last| last >= count)
            || omitted.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Ok(false);
        }
        let mut functions = world.resource::<DrawFunctions<BPI>>().write();
        functions.prepare(world);
        let mut draw = |ordinal: usize, item: BPI, kind| -> Result<bool, DrawError> {
            if !keep_going(ordinal, &item, kind) {
                return Ok(false);
            }
            if let Some(draw) = functions.get_mut(item.draw_function()) {
                draw.draw(world, pass, view, &item)?;
            }
            Ok(true)
        };
        let mut prefix = 0;
        if !self.phase.visit_batchable(world, &mut |item, kind| {
            let result = draw(prefix, item, kind);
            prefix += 1;
            result
        })? {
            return Ok(false);
        }
        let mut start = 0;
        for end in omitted.iter().copied().chain(core::iter::once(count)) {
            for index in start..end {
                let Some(item) = self.item(index) else {
                    return Ok(false);
                };
                if !draw(
                    self.batchables + index as usize,
                    item,
                    PreparedBinnedItemKind::Unbatchable,
                )? {
                    return Ok(false);
                }
            }
            start = end + 1;
        }
        let mut suffix = self.batchables + count as usize;
        self.phase.visit_non_mesh(&mut |item, kind| {
            let result = draw(suffix, item, kind);
            suffix += 1;
            result
        })
    }
}
