//! Frame-local traversal of direct unbatchable items prepared by GPU preprocessing.

use super::{
    BinnedPhaseItem, BinnedRenderPhase, BinnedRenderPhaseBatchSets, DrawError, DrawFunctions,
    PhaseItemExtraIndex, PreparedBinnedItemKind, TrackedRenderPass, UnbatchableBinnedEntities,
    UnbatchableBinnedEntityIndexSet,
};
use crate::sync_world::{MainEntity, MainEntityHashMap};
use bevy_ecs::prelude::*;
use bevy_log::debug;
use bevy_platform::{
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};
use core::{mem::size_of, ops::Range, time::Duration};
use indexmap::IndexMap;

struct DirectBin {
    ordinal_end: u32,
    output_start: u32,
    candidate: bool,
}

static NEXT_CAPTURE: AtomicU64 = AtomicU64::new(1);

pub(crate) struct DirectCapture<K> {
    generation: u64,
    request: Option<(u32, Duration, usize)>,
    ready: Option<(u32, Duration)>,
    meshes: Vec<K>,
    bins: Vec<DirectBin>,
}

impl<K: Ord> DirectCapture<K> {
    pub(crate) fn seal<BK>(&mut self, bins: &IndexMap<(BK, K), UnbatchableBinnedEntities>) {
        self.ready = None;
        let Some((frame, allowance, limit)) = self.request.take() else {
            return;
        };
        let started = Instant::now();
        let mesh_bytes = self.meshes.capacity() * size_of::<K>();
        if bins.len() > limit.saturating_sub(mesh_bytes) / size_of::<DirectBin>()
            || self.bins.try_reserve_exact(bins.len()).is_err()
            || self.bytes() > limit
        {
            debug!(
                frame,
                bins = bins.len(),
                byte_limit = limit,
                "direct phase capture exceeded its memory allowance"
            );
            self.bins = Vec::new();
            self.meshes = Vec::new();
            return;
        }

        let mut ordinal_end = 0u32;
        for (index, ((_, key), bin)) in bins.iter().enumerate() {
            if index % 64 == 0 && started.elapsed() >= allowance {
                break;
            }
            // Stock appends an output index only after emitting the work item.
            // A skipped input makes the prepared range shorter than the bin.
            let size = bin.entities.len();
            let output_start = match &bin.buffer_indices {
                UnbatchableBinnedEntityIndexSet::NoEntities if size == 0 => 0,
                UnbatchableBinnedEntityIndexSet::Sparse {
                    instance_range,
                    first_indirect_parameters_index: None,
                } if instance_range.len() == size => instance_range.start,
                _ => {
                    debug!(
                        frame,
                        bin = index,
                        "direct phase capture rejected a missing input index or non-direct range"
                    );
                    return;
                }
            };
            let Some(end) = u32::try_from(size)
                .ok()
                .and_then(|size| ordinal_end.checked_add(size))
            else {
                return;
            };
            ordinal_end = end;
            self.bins.push(DirectBin {
                ordinal_end,
                output_start,
                candidate: self.meshes.binary_search(key).is_ok(),
            });
        }
        let elapsed = started.elapsed();
        if elapsed >= allowance || self.bins.len() != bins.len() {
            debug!(
                frame,
                captured_bins = self.bins.len(),
                bins = bins.len(),
                allowance_us = allowance.as_micros() as u64,
                elapsed_us = elapsed.as_micros() as u64,
                "direct phase capture exceeded its time allowance"
            );
            return;
        }
        self.ready = Some((frame, elapsed));
    }

    pub(crate) fn invalidate(&mut self) {
        self.request = None;
        self.ready = None;
    }

    fn bytes(&self) -> usize {
        self.bins.capacity() * size_of::<DirectBin>() + self.meshes.capacity() * size_of::<K>()
    }

    fn unbatchable_count(&self) -> u32 {
        self.bins.last().map_or(0, |bin| bin.ordinal_end)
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

/// An item in a prepared direct bin, with its exact entity and output slot.
pub struct PreparedDirectItem<'a, BPI: BinnedPhaseItem> {
    keys: &'a (BPI::BatchSetKey, BPI::BinKey),
    entity: (Entity, MainEntity),
    output: u32,
}

impl<BPI: BinnedPhaseItem> PreparedDirectItem<'_, BPI> {
    /// The source entity for membership validation.
    pub fn main_entity(&self) -> MainEntity {
        self.entity.1
    }

    /// Materialize the stock phase item only when a source claim exists.
    pub fn into_phase_item(self) -> BPI {
        BPI::new(
            self.keys.0.clone(),
            self.keys.1.clone(),
            self.entity,
            self.output..self.output + 1,
            PhaseItemExtraIndex::None,
        )
    }
}

struct PreparedDirectBin<'a, BPI: BinnedPhaseItem> {
    keys: &'a (BPI::BatchSetKey, BPI::BinKey),
    entities: &'a MainEntityHashMap<Entity>,
    ordinals: Range<u32>,
    output_start: u32,
    candidate: bool,
}

impl<'a, BPI: BinnedPhaseItem> PreparedDirectBin<'a, BPI> {
    fn items(self) -> impl Iterator<Item = (u32, PreparedDirectItem<'a, BPI>)> {
        let (keys, start, output_start) = (self.keys, self.ordinals.start, self.output_start);
        self.ordinals
            .zip(self.entities)
            .map(move |(ordinal, (&main, &render))| {
                (
                    ordinal,
                    PreparedDirectItem {
                        keys,
                        entity: (render, main),
                        output: output_start + (ordinal - start),
                    },
                )
            })
    }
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
                bins: Vec::new(),
            })
        });
        capture.bins.clear();
        capture.ready = None;
        capture.generation = NEXT_CAPTURE.fetch_add(1, Ordering::Relaxed);
        capture.request = Some((frame, time, bytes));
        capture.meshes = bins;
    }

    pub(crate) fn direct_capture_requested(&self) -> bool {
        self.direct_capture
            .as_deref()
            .is_some_and(|capture| capture.request.is_some())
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
        if frame != prepared_frame
            || !self.multidrawable_meshes.is_empty()
            || self.unbatchable_meshes.len() != capture.bins.len()
        {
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
            + capture.unbatchable_count() as usize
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
    pub fn candidates(&self) -> impl Iterator<Item = (u32, PreparedDirectItem<'_, BPI>)> + '_ {
        self.bins()
            .filter(|bin| bin.candidate)
            .flat_map(PreparedDirectBin::items)
    }

    fn bins(&self) -> impl Iterator<Item = PreparedDirectBin<'_, BPI>> + '_ {
        self.phase
            .unbatchable_meshes
            .iter()
            .zip(&self.capture.bins)
            .scan(0, |start, ((keys, stock), capture)| {
                let ordinals = *start..capture.ordinal_end;
                *start = capture.ordinal_end;
                Some(PreparedDirectBin {
                    keys,
                    entities: &stock.entities,
                    ordinals,
                    output_start: capture.output_start,
                    candidate: capture.candidate,
                })
            })
    }

    fn valid_selection(&self, selected: &[u32]) -> bool {
        selected
            .last()
            .is_none_or(|&last| last < self.capture.unbatchable_count())
            && selected.windows(2).all(|pair| pair[0] < pair[1])
    }

    /// Visit the selected ordinals in stock order, skipping whole unrelated
    /// bins. Returns false for an invalid selection or an interrupted visit.
    pub fn visit_selected<E>(
        &self,
        selected: &[u32],
        mut visit: impl FnMut(BPI) -> Result<bool, E>,
    ) -> Result<bool, E> {
        if !self.valid_selection(selected) {
            return Ok(false);
        }
        let mut selected = selected.iter().copied().peekable();
        for bin in self.bins() {
            let Some(&first) = selected.peek() else {
                return Ok(true);
            };
            let end = bin.ordinals.end;
            if first >= end {
                continue;
            }
            let mut next = bin.ordinals.start;
            let mut items = bin.items();
            while let Some(ordinal) = selected.next_if(|&ordinal| ordinal < end) {
                let Some((_, item)) = items.nth((ordinal - next) as usize) else {
                    return Ok(false);
                };
                if !visit(item.into_phase_item())? {
                    return Ok(false);
                }
                next = ordinal + 1;
            }
        }
        Ok(selected.peek().is_none())
    }

    /// Draw the complementary prepared spans with the normal registered tuples.
    /// `omitted` is the sorted exact set revalidated by the owning renderer.
    /// A renderer may resolve an unbatchable draw directly. Returning false
    /// leaves the pass untouched and dispatches the item's registered tuple.
    pub fn render_retained<'w>(
        &self,
        world: &'w World,
        pass: &mut TrackedRenderPass<'w>,
        view: Entity,
        omitted: &[u32],
        mut keep_going: impl FnMut(usize, &BPI, PreparedBinnedItemKind) -> bool,
        mut draw_prepared: impl FnMut(&BPI, &mut TrackedRenderPass<'w>) -> bool,
    ) -> Result<bool, DrawError>
    where
        'a: 'w,
    {
        if !self.valid_selection(omitted) {
            return Ok(false);
        }
        let mut functions = world.resource::<DrawFunctions<BPI>>().write();
        functions.prepare(world);
        let mut draw = |ordinal: usize, item: BPI, kind| -> Result<bool, DrawError> {
            if !keep_going(ordinal, &item, kind) {
                return Ok(false);
            }
            if kind == PreparedBinnedItemKind::Unbatchable && draw_prepared(&item, pass) {
                return Ok(true);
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
        let mut omitted = omitted.iter().copied().peekable();
        let mut unbatchables = 0;
        for (ordinal, item) in self.bins().flat_map(PreparedDirectBin::items) {
            unbatchables += 1;
            if omitted.next_if_eq(&ordinal).is_some() {
                continue;
            }
            if !draw(
                self.batchables + ordinal as usize,
                item.into_phase_item(),
                PreparedBinnedItemKind::Unbatchable,
            )? {
                return Ok(false);
            }
        }
        if unbatchables != self.capture.unbatchable_count() || omitted.peek().is_some() {
            return Ok(false);
        }
        let mut suffix = self.batchables + unbatchables as usize;
        self.phase.visit_non_mesh(&mut |item, kind| {
            let result = draw(suffix, item, kind);
            suffix += 1;
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        batching::gpu_preprocessing::GpuPreprocessingMode,
        render_phase::{BinnedRenderPhaseType, InputUniformIndex, PhaseItem, PhaseItemBatchSetKey},
    };
    use bevy_material::labels::DrawFunctionId;

    #[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
    struct BatchKey;

    impl PhaseItemBatchSetKey for BatchKey {
        fn indexed(&self) -> bool {
            false
        }
    }

    struct Item {
        entity: (Entity, MainEntity),
        range: Range<u32>,
        extra_index: PhaseItemExtraIndex,
    }

    impl PhaseItem for Item {
        fn entity(&self) -> Entity {
            self.entity.0
        }

        fn main_entity(&self) -> MainEntity {
            self.entity.1
        }

        fn draw_function(&self) -> DrawFunctionId {
            unreachable!("test visits prepared items without drawing")
        }

        fn batch_range(&self) -> &Range<u32> {
            &self.range
        }

        fn batch_range_mut(&mut self) -> &mut Range<u32> {
            &mut self.range
        }

        fn extra_index(&self) -> PhaseItemExtraIndex {
            self.extra_index.clone()
        }

        fn batch_range_and_extra_index_mut(
            &mut self,
        ) -> (&mut Range<u32>, &mut PhaseItemExtraIndex) {
            (&mut self.range, &mut self.extra_index)
        }
    }

    impl BinnedPhaseItem for Item {
        type BatchSetKey = BatchKey;
        type BinKey = u8;

        fn new(
            _: BatchKey,
            _: u8,
            entity: (Entity, MainEntity),
            range: Range<u32>,
            extra_index: PhaseItemExtraIndex,
        ) -> Self {
            Self {
                entity,
                range,
                extra_index,
            }
        }
    }

    fn bin(world: &mut World, count: u32, instance_range: Range<u32>) -> UnbatchableBinnedEntities {
        UnbatchableBinnedEntities {
            entities: (0..count)
                .map(|_| (world.spawn_empty().id().into(), world.spawn_empty().id()))
                .collect(),
            model_owned_direct: None,
            buffer_indices: UnbatchableBinnedEntityIndexSet::Sparse {
                instance_range,
                first_indirect_parameters_index: None,
            },
        }
    }

    fn seal(phase: &mut BinnedRenderPhase<Item>, time: Duration, bytes: usize) {
        phase.request_direct_capture(12, vec![2, 3], time, bytes);
        phase
            .direct_capture
            .as_deref_mut()
            .unwrap()
            .seal(&phase.unbatchable_meshes);
    }

    #[test]
    fn direct_capture_keeps_producer_order_and_requires_all_output_slots() {
        let mut phase = BinnedRenderPhase::<Item>::new(GpuPreprocessingMode::PreprocessingOnly);
        let mut world = World::new();
        phase
            .unbatchable_meshes
            .insert((BatchKey, 1), bin(&mut world, 2, 14..16));
        phase
            .unbatchable_meshes
            .insert((BatchKey, 2), bin(&mut world, 4, 16..20));
        phase
            .unbatchable_meshes
            .insert((BatchKey, 3), bin(&mut world, 3, 20..23));
        seal(&mut phase, Duration::from_secs(1), 4096);

        let capture = phase.prepared_direct_capture(12).unwrap();
        let mut stock = Vec::new();
        phase
            .visit_prepared::<()>(&world, |item, _| {
                stock.push((item.entity, item.range));
                Ok(true)
            })
            .unwrap();
        assert_eq!(capture.phase_items(), stock.len());
        let candidates = capture
            .candidates()
            .map(|(ordinal, candidate)| {
                let main = candidate.main_entity();
                let item = candidate.into_phase_item();
                assert_eq!(main, item.main_entity());
                assert_eq!((item.entity, item.range), stock[ordinal as usize]);
                ordinal
            })
            .collect::<Vec<_>>();
        assert_eq!(candidates, [2, 3, 4, 5, 6, 7, 8]);
        let mut selected = Vec::new();
        assert!(
            capture
                .visit_selected::<()>(&[1, 3, 5, 8], |item| {
                    selected.push((item.entity, item.range));
                    Ok(true)
                })
                .unwrap()
        );
        assert_eq!(selected, [1, 3, 5, 8].map(|index| stock[index].clone()));
        for invalid in [&[3, 2][..], &[2, 2], &[9]] {
            assert!(
                !capture
                    .visit_selected::<()>(invalid, |_| unreachable!())
                    .unwrap()
            );
        }
        assert!(phase.prepared_direct_capture(11).is_none());

        phase.add(
            BatchKey,
            1,
            (world.spawn_empty().id(), stock[0].0.1),
            InputUniformIndex(0),
            BinnedRenderPhaseType::UnbatchableMesh,
        );
        assert!(phase.prepared_direct_capture(12).is_none());
        phase
            .unbatchable_meshes
            .insert((BatchKey, 2), bin(&mut world, 4, 16..19));
        seal(&mut phase, Duration::from_secs(1), 4096);
        assert!(phase.prepared_direct_capture(12).is_none());
    }

    #[test]
    fn model_owned_direct_keeps_stock_order_and_skips_only_real_gpu_inputs() {
        use crate::render_phase::UnbatchableBinnedEntityIndices;
        use nonmax::NonMaxU32;

        let mut phase = BinnedRenderPhase::<Item>::new(GpuPreprocessingMode::PreprocessingOnly);
        let mut world = World::new();
        for _ in 0..5 {
            let main = world.spawn_empty().id().into();
            phase.add(
                BatchKey,
                1,
                (Entity::PLACEHOLDER, main),
                InputUniformIndex(0),
                BinnedRenderPhaseType::UnbatchableMesh,
            );
        }
        let key = (BatchKey, 1);
        let order: Vec<_> = phase.unbatchable_meshes[&key]
            .entities
            .keys()
            .copied()
            .collect();
        let owned = order[1];
        let missing = order[2];
        let missing_owned = order[3];
        let render = Entity::PLACEHOLDER;
        assert!(!phase.mark_model_owned_direct(&BatchKey, &1, owned, world.spawn_empty().id()));
        assert!(!phase.mark_model_owned_direct(&BatchKey, &2, owned, render));
        for main in [owned, missing_owned, owned] {
            assert!(phase.mark_model_owned_direct(&BatchKey, &1, main, render));
        }
        let mut generated = 40..;
        let skipped = phase.unbatchable_meshes[&key].prepare_model_owned_direct(
            |main| (main != missing && main != missing_owned).then(|| NonMaxU32::new(1).unwrap()),
            |_| generated.next().unwrap(),
        );
        assert_eq!(skipped, Some(1));
        assert_eq!(generated.next(), Some(42));
        let mut stock = Vec::new();
        phase
            .visit_prepared::<()>(&world, |item, kind| {
                assert_eq!(kind, PreparedBinnedItemKind::Unbatchable);
                stock.push((item.main_entity(), item.range));
                Ok(true)
            })
            .unwrap();
        assert_eq!(
            stock,
            [(order[0], 40..41), (owned, 0..1), (order[4], 41..42)]
        );
        assert!(!phase.has_prepared_direct_unbatchable_pair(BatchKey, 1, owned, render));
        assert!(
            phase
                .prepared_direct_unbatchable(BatchKey, 1, missing, render)
                .is_none()
        );
        seal(&mut phase, Duration::from_secs(1), 4096);
        assert!(phase.prepared_direct_capture(12).is_none());

        phase.prepare_for_new_frame();
        assert!(
            phase.unbatchable_meshes[&key]
                .prepare_model_owned_direct(|_| unreachable!(), |_| unreachable!())
                .is_none()
        );
        assert!(phase.mark_model_owned_direct(&BatchKey, &1, owned, render));
        let mixed = &mut phase.unbatchable_meshes[&key];
        assert_eq!(
            mixed.prepare_model_owned_direct(|_| NonMaxU32::new(2), |_| 51),
            Some(1)
        );
        assert!(phase.has_prepared_direct_unbatchable_pair(BatchKey, 1, owned, render));
        let item = phase
            .prepared_direct_unbatchable(BatchKey, 1, owned, render)
            .unwrap();
        assert_eq!(item.range, 0..1);
        phase.prepare_for_new_frame();
        assert!(phase.mark_model_owned_direct(&BatchKey, &1, owned, render));
        assert!(phase.should_prepare_model_owned_direct());
        phase.request_direct_capture(13, vec![1], Duration::from_secs(1), 4096);
        assert!(!phase.should_prepare_model_owned_direct());
        assert!(!phase.mark_model_owned_direct(&BatchKey, &1, owned, render));
        for i in 0..5 {
            phase.unbatchable_meshes[&key]
                .buffer_indices
                .add(UnbatchableBinnedEntityIndices {
                    instance_index: 40 + i,
                    extra_index: PhaseItemExtraIndex::None,
                });
        }
        phase
            .direct_capture
            .as_deref_mut()
            .unwrap()
            .seal(&phase.unbatchable_meshes);
        assert_eq!(phase.prepared_direct_capture(13).unwrap().phase_items(), 5);
    }

    #[test]
    fn model_owned_marks_follow_current_queue_mutations_and_the_view_mode() {
        let mut world = World::new();
        let main = world.spawn_empty().id().into();
        let render = Entity::PLACEHOLDER;
        for mode in [GpuPreprocessingMode::None, GpuPreprocessingMode::Culling] {
            let mut phase = BinnedRenderPhase::<Item>::new(mode);
            phase.add(
                BatchKey,
                1,
                (render, main),
                InputUniformIndex(1),
                BinnedRenderPhaseType::UnbatchableMesh,
            );
            assert!(!phase.mark_model_owned_direct(&BatchKey, &1, main, render));
        }
        let mut phase = BinnedRenderPhase::<Item>::new(GpuPreprocessingMode::PreprocessingOnly);
        for kind in [
            BinnedRenderPhaseType::NonMesh,
            BinnedRenderPhaseType::BatchableMesh,
        ] {
            phase.add(BatchKey, 1, (render, main), InputUniformIndex(1), kind);
            assert!(!phase.mark_model_owned_direct(&BatchKey, &1, main, render));
            phase.remove(main);
        }
        phase.add(
            BatchKey,
            1,
            (render, main),
            InputUniformIndex(1),
            BinnedRenderPhaseType::UnbatchableMesh,
        );
        assert!(phase.mark_model_owned_direct(&BatchKey, &1, main, render));
        let replacement = world.spawn_empty().id();
        phase.add(
            BatchKey,
            1,
            (replacement, main),
            InputUniformIndex(2),
            BinnedRenderPhaseType::UnbatchableMesh,
        );
        assert!(
            phase.unbatchable_meshes[&(BatchKey, 1)]
                .prepare_model_owned_direct(|_| unreachable!(), |_| unreachable!())
                .is_none()
        );
        assert!(!phase.mark_model_owned_direct(&BatchKey, &1, main, render));
        assert!(phase.mark_model_owned_direct(&BatchKey, &1, main, replacement));
        phase.remove(main);
        assert!(!phase.mark_model_owned_direct(&BatchKey, &1, main, replacement));
    }

    #[test]
    fn direct_capture_charges_per_bin_storage_and_enforces_its_deadline() {
        let mut phase = BinnedRenderPhase::<Item>::new(GpuPreprocessingMode::PreprocessingOnly);
        let mut world = World::new();
        phase
            .unbatchable_meshes
            .insert((BatchKey, 2), bin(&mut world, 32964, 1..32965));
        seal(&mut phase, Duration::from_secs(1), 64);
        let capture = phase.prepared_direct_capture(12).unwrap();
        assert_eq!(capture.phase_items(), 32964);
        assert!(capture.allocation_bytes() <= 64);

        seal(&mut phase, Duration::ZERO, 64);
        assert!(phase.prepared_direct_capture(12).is_none());
        seal(&mut phase, Duration::from_secs(1), 1);
        assert!(phase.prepared_direct_capture(12).is_none());
    }
}
