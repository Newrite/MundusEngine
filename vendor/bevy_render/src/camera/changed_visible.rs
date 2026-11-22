use super::DirtySpecializations;
use crate::sync_world::{MainEntity, MainEntityHashSet};
use crate::view::{RenderVisibleEntities, RenderVisibleEntitiesClass, RetainedViewEntity};
use bevy_ecs::change_detection::{Ref, Tick};
use bevy_ecs::prelude::{DetectChanges, Entity, Res};
use bevy_platform::collections::HashSet;
use bevy_platform::time::Instant;
use itertools::Either;
use std::sync::OnceLock;

type Pair = (Entity, MainEntity);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Source {
    view: RetainedViewEntity,
    visibility: Tick,
    dirty: Tick,
}

/// The current changed subset of one concrete visibility class.
/// Initialized only on a non-wipe traversal with changed renderables.
#[derive(Default, Debug)]
pub struct ChangedVisibleCache(OnceLock<(Source, Vec<Pair>)>);

impl Clone for ChangedVisibleCache {
    fn clone(&self) -> Self {
        // A copied visibility component belongs to a different source lifetime.
        Self::default()
    }
}

impl ChangedVisibleCache {
    pub(crate) fn clear(&mut self) {
        self.0.take();
    }
}

/// Specialization inputs from one retained view and one concrete visibility class.
/// Only the changed-visible portion is shared. Each pass owns its pending queues.
#[derive(Clone, Copy, Debug)]
pub struct VisibleSpecializations<'a> {
    dirty: &'a DirtySpecializations,
    view: RetainedViewEntity,
    visible: &'a RenderVisibleEntitiesClass,
    ticks: Option<(Tick, Tick)>,
}

impl<'a> VisibleSpecializations<'a> {
    pub(super) fn stock(
        dirty: &'a DirtySpecializations,
        view: RetainedViewEntity,
        visible: &'a RenderVisibleEntitiesClass,
    ) -> Self {
        Self {
            dirty,
            view,
            visible,
            ticks: None,
        }
    }

    /// Derives both source revisions from the actual ECS reads of this consumer.
    pub fn for_class<C: 'static>(
        dirty: &'a Res<DirtySpecializations>,
        view: RetainedViewEntity,
        owner: Ref<'a, RenderVisibleEntities>,
    ) -> Option<Self> {
        let ticks = dirty
            .reuse_changed_visible
            .then(|| (owner.last_changed(), dirty.last_changed()));
        let visible = owner.into_inner().get::<C>()?;
        Some(Self {
            dirty,
            view,
            visible,
            ticks,
        })
    }

    fn changed(self) -> impl Iterator<Item = (&'a Entity, &'a MainEntity)> {
        self.dirty
            .changed_renderables
            .iter()
            .filter_map(move |main| {
                self.dirty
                    .entity_pair_from_visible_main_entity(self.visible, main)
            })
    }

    fn changed_pairs(self) -> impl Iterator<Item = (&'a Entity, &'a MainEntity)> {
        if let Some((visibility, dirty)) = self.ticks
            && !self.dirty.changed_renderables.is_empty()
        {
            let source = Source {
                view: self.view,
                visibility,
                dirty,
            };
            let (cached, pairs) = self.visible.changed_visible.0.get_or_init(|| {
                let start = tracing::enabled!(tracing::Level::TRACE).then(Instant::now);
                let pairs: Vec<_> = self
                    .changed()
                    .map(|(render, main)| (*render, *main))
                    .collect();
                if let Some(start) = start {
                    tracing::trace!(
                        view = ?self.view,
                        changed = self.dirty.changed_renderables.len(),
                        matched = pairs.len(),
                        elapsed_ns = start.elapsed().as_nanos(),
                        "built changed-visible pairs"
                    );
                }
                (source, pairs)
            });
            if *cached == source {
                tracing::trace!(view = ?self.view, matched = pairs.len(), "used changed-visible pairs");
                return Either::Left(pairs.iter().map(|(r, m)| (r, m)));
            }
            // A same-frame mutation or another retained view reads the live set.
        }
        Either::Right(self.changed())
    }

    fn candidates(self) -> impl Iterator<Item = (&'a Entity, &'a MainEntity)> {
        if self.dirty.must_wipe_specializations_for_view(self.view) {
            Either::Left(self.visible.iter_visible())
        } else {
            Either::Right(
                self.visible
                    .added_entities()
                    .iter()
                    .map(|(r, m)| (r, m))
                    .chain(self.changed_pairs()),
            )
        }
    }

    /// Includes visible pending pairs, preserving specialization's original duplicates.
    pub fn iter_to_specialize(
        self,
        pending: &'a HashSet<Pair>,
    ) -> impl Iterator<Item = (&'a Entity, &'a MainEntity)> {
        self.candidates()
            .chain(pending.iter().filter_map(move |(r, m)| {
                self.visible
                    .entity_pair_is_visible(*r, *m)
                    .then_some((r, m))
            }))
    }

    /// Includes all pending pairs and admits only the first occurrence per main entity.
    pub fn iter_to_queue(
        self,
        pending: &'a HashSet<Pair>,
        queued: &'a mut MainEntityHashSet,
    ) -> impl Iterator<Item = (&'a Entity, &'a MainEntity)> {
        queued.clear();
        self.candidates()
            .chain(pending.iter().map(|(r, m)| (r, m)))
            .filter(move |(_, m)| queued.insert(**m))
    }

    /// Dequeue also visits invisible changed and removed entities.
    pub fn iter_to_dequeue(self) -> impl Iterator<Item = &'a MainEntity> {
        self.dirty.iter_to_dequeue(self.view, self.visible)
    }
}
