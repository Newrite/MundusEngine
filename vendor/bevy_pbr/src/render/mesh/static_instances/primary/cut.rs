//! Independently replaceable source partitions on one physical camera.
use super::*;
use bevy_camera::visibility::CpuVisibilityScopes;
use std::collections::BTreeMap;

/// Stable authored world footprint. The same key on different cameras is independent.
pub type StaticMeshCutScope = NonZeroU64;
type Scope = Option<StaticMeshCutScope>;
type Address = (Entity, Scope);

/// One entry owns one complete source roster. Its packet's two alternative
/// frontiers may each comprise several child representations. Every physical
/// source or alias belongs to at most one footprint in this camera.
/// Use instead of installing a single packet/flat selection on the camera.
#[derive(Component, Default)]
#[require(CpuVisibilityScopes)]
pub struct StaticMeshPrimaryCut {
    pub(super) slots: BTreeMap<StaticMeshCutScope, Slot>,
    claimed: MainEntityHashMap<StaticMeshCutScope>,
}
pub(super) struct Slot {
    pub(super) added: Option<CpuVisibilitySelection>,
    pub(super) promotion_frame: Option<u32>,
    pub(super) preview: Option<StaticMeshPromotionCandidate>,
    pub(super) successor: Option<RegionalSuccessor>,
    pub(super) packet: StaticMeshPrimaryPacket,
    pub(super) intent: Option<StaticMeshPrimaryIntent>,
    pub(super) residual: CpuVisibilitySelection,
    pub(super) complete: CpuVisibilitySelection,
}

/// One independently prepared representation of the incumbent's exact cover.
pub(super) struct RegionalSuccessor {
    pub(super) intent: StaticMeshPrimaryIntent,
    pub(super) added: CpuVisibilitySelection,
    pub(super) removed: CpuVisibilitySelection,
}

impl StaticMeshPrimaryCut {
    /// Nominate the current same-coverage successor without changing ownership.
    /// Common aliases retain their phase and model records while the new ones warm.
    pub fn request_regional_successor(
        &mut self,
        key: StaticMeshCutScope,
        intent: StaticMeshPrimaryIntent,
    ) -> bool {
        use StaticMeshRangeFrontier::Parent;
        let Some(slot) = self.slots.get_mut(&key) else {
            return false;
        };
        if intent.frontier != Parent
            || intent.is_planar()
            || intent.packet.0.authority.withdrawn.load(Ordering::Acquire)
        {
            return false;
        }
        if let Some(staged) = &mut slot.successor
            && Arc::ptr_eq(&staged.intent.packet.0, &intent.packet.0)
        {
            staged.intent = intent;
            return true;
        }
        let old = &slot.packet;
        let next = &intent.packet;
        if slot.preview.is_some()
            || slot.added.is_some()
            || old.coverage_frame().is_none()
            || !next.is_authoritative_regional()
            || next.generation() <= old.generation()
            || next.0.sources != old.0.sources
            || !old
                .regional_coverage(Parent)
                .zip(next.regional_coverage(Parent))
                .is_some_and(|(old, next)| old.same_authority(next))
            || next.0.aliases.iter().any(|id| {
                self.claimed.get(id).is_some_and(|&owner| owner != key)
                    || slot.complete.candidates().binary_search(&id.id()).is_ok()
            })
            || !next.bind_scope(Some(key))
        {
            return false;
        }
        fn difference(a: &[MainEntity], b: &[MainEntity]) -> CpuVisibilitySelection {
            CpuVisibilitySelection::new(
                a.iter()
                    .filter(|id| b.binary_search(id).is_err())
                    .map(|id| id.id()),
            )
        }
        let added = difference(&next.0.aliases, &old.0.aliases);
        let removed = difference(&old.0.aliases, &next.0.aliases);
        self.cancel_regional_successor(key);
        self.claimed
            .extend(added.candidates().iter().map(|&e| (e.into(), key)));
        self.slots.get_mut(&key).unwrap().successor = Some(RegionalSuccessor {
            intent,
            added,
            removed,
        });
        true
    }

    pub fn cancel_regional_successor(&mut self, key: StaticMeshCutScope) {
        if let Some(staged) = self.slots.get_mut(&key).and_then(|s| s.successor.take()) {
            for &id in staged.added.candidates() {
                self.claimed.remove(&MainEntity::from(id));
            }
        }
    }

    pub(super) fn commit_regional_successor(&mut self, key: StaticMeshCutScope) {
        let slot = self.slots.get_mut(&key).unwrap();
        let staged = slot.successor.take().unwrap();
        for &id in staged.removed.candidates() {
            self.claimed.remove(&MainEntity::from(id));
        }
        slot.packet.withdraw_steady();
        slot.packet = staged.intent.packet.clone();
        slot.intent = Some(staged.intent);
    }

    /// Install a new disjoint footprint or replace its immutable membership.
    /// Replacement covers exactly the previous source roster; a cold independent
    /// generation restarts this footprint in stock overlap. To retain a warm
    /// outgoing frontier, extend its packet with a checked alternative first.
    pub fn install(&mut self, key: StaticMeshCutScope, packet: StaticMeshPrimaryPacket) -> bool {
        if packet.0.authority.withdrawn.load(Ordering::Acquire) {
            return false;
        }
        if let Some(slot) = self.slots.get(&key)
            && Arc::ptr_eq(&slot.packet.0, &packet.0)
        {
            return true;
        }
        let complete = CpuVisibilitySelection::new(packet.source_ids().iter().map(|s| s.id()));
        self.install_partial(key, complete, packet)
    }

    /// Install an exact proxy subset of a fixed original footprint. Every
    /// other original entity remains in stock culling, extraction and drawing.
    /// The placement owner must prove each claimed physical source draw is
    /// completely covered, including all its instance rows. Changing the
    /// covered subset uses ordinary stock overlap for recovery before a fresh
    /// target is eligible. A stable sibling's roster is never consulted.
    pub fn install_partial(
        &mut self,
        key: StaticMeshCutScope,
        complete: CpuVisibilitySelection,
        packet: StaticMeshPrimaryPacket,
    ) -> bool {
        if packet.0.authority.withdrawn.load(Ordering::Acquire) {
            return false;
        }
        let old = self.slots.get(&key);
        let reauthorized = old.is_some_and(|slot| {
            packet.is_authoritative_regional()
                && slot.packet.is_authoritative_regional()
                && packet.same_source(&slot.packet)
                && !Arc::ptr_eq(&slot.packet.0, &packet.0)
        });
        if reauthorized && old.is_some_and(|slot| packet.generation() <= slot.packet.generation()) {
            return false;
        }
        if let Some(slot) = old.filter(|_| !reauthorized) {
            if let Some(extra) = &slot.added {
                if complete.candidates().len()
                    != slot.complete.candidates().len() + extra.candidates().len()
                    || slot
                        .complete
                        .candidates()
                        .iter()
                        .chain(extra.candidates())
                        .any(|id| complete.candidates().binary_search(id).is_err())
                {
                    return false;
                }
            } else if !slot.complete.same_selection(&complete)
                && slot.complete.candidates() != complete.candidates()
            {
                return false;
            }
            if Arc::ptr_eq(&slot.packet.0, &packet.0) {
                return true;
            }
        }
        if packet
            .0
            .sources
            .iter()
            .any(|id| complete.candidates().binary_search(&id.id()).is_err())
            || packet
                .0
                .aliases
                .iter()
                .any(|id| complete.candidates().binary_search(&id.id()).is_ok())
            || complete
                .candidates()
                .iter()
                .map(|&id| MainEntity::from(id))
                .chain(packet.0.aliases.iter().copied())
                .any(|id| self.claimed.get(&id).is_some_and(|&other| other != key))
            || packet.0.authority.withdrawn.load(Ordering::Acquire)
            || !packet.bind_scope(Some(key))
        {
            return false;
        }
        let residual = CpuVisibilitySelection::new(
            complete
                .candidates()
                .iter()
                .copied()
                .filter(|id| !packet.0.sources.contains(&MainEntity::from(*id))),
        );
        if let Some(old) = old {
            if let Some(staged) = &old.successor {
                for &id in staged.added.candidates() {
                    self.claimed.remove(&MainEntity::from(id));
                }
            }
            if let Some(preview) = &old.preview {
                preview.retire();
                for id in preview.aliases() {
                    self.claimed.remove(id);
                }
            }
            for alias in &old.packet.0.aliases {
                self.claimed.remove(alias);
            }
            if !packet.same_source(&old.packet) {
                old.packet.withdraw_steady();
            }
            if reauthorized {
                old.packet.clear_receipts();
                for source in old.complete.candidates()
                    .iter()
                    .chain(old.added.iter().flat_map(|added| added.candidates()))
                {
                    self.claimed.remove(&MainEntity::from(*source));
                }
                self.claimed
                    .extend(complete.candidates().iter().map(|&e| (e.into(), key)));
            }
        } else {
            self.claimed
                .extend(complete.candidates().iter().map(|&e| (e.into(), key)));
        }
        self.claimed
            .extend(packet.0.aliases.iter().map(|&id| (id, key)));
        self.slots.insert(
            key,
            Slot {
                added: None,
                preview: None,
                successor: None,
                promotion_frame: None,
                packet,
                intent: None,
                complete,
                residual,
            },
        );
        true
    }

    /// Extend the authenticated ordinary population before previewing a
    /// larger parent. Existing source IDs and incumbent assets stay untouched.
    pub fn extend_stock(&mut self, key: StaticMeshCutScope, added: CpuVisibilitySelection) -> bool {
        let Some(slot) = self.slots.get_mut(&key) else {
            return false;
        };
        if slot.preview.is_some()
            || slot.successor.is_some()
            || slot.packet.0.authority.withdrawn.load(Ordering::Acquire)
            || added.candidates().is_empty()
            || added
                .candidates()
                .iter()
                .any(|&id| self.claimed.contains_key(&MainEntity::from(id)))
        {
            return false;
        }
        self.claimed
            .extend(added.candidates().iter().map(|&id| (id.into(), key)));
        slot.residual = CpuVisibilitySelection::new(
            slot.residual
                .candidates()
                .iter()
                .chain(added.candidates())
                .copied(),
        );
        slot.added = Some(CpuVisibilitySelection::new(
            slot.added
                .iter()
                .flat_map(|s| s.candidates())
                .chain(added.candidates())
                .copied(),
        ));
        true
    }

    /// Prepare a strict superset while the outgoing footprint still emits.
    /// Delta stock remains ordinary. Only distinct incoming alias bindings
    /// may be reserved. A rejected proposal leaves any previous one intact.
    pub fn preview_promotion(
        &mut self,
        key: StaticMeshCutScope,
        proposal: Arc<StaticMeshPromotionCoverage>,
        aliases: Box<[MainEntity]>,
    ) -> Option<StaticMeshPromotionCandidate> {
        let slot = self.slots.get_mut(&key)?;
        if slot.successor.is_some()
            || !Arc::ptr_eq(&proposal.outgoing().packet.0, &slot.packet.0)
            || slot.packet.0.authority.withdrawn.load(Ordering::Acquire)
            || proposal.delta().iter().any(|d| {
                slot.residual
                    .candidates()
                    .binary_search(&d.draw.id())
                    .is_err()
            })
        {
            return None;
        }
        let next = StaticMeshPromotionCandidate::new(proposal, aliases, &slot.residual)?;
        if next.aliases().iter().any(|id| {
            self.claimed.contains_key(id)
                && slot
                    .preview
                    .as_ref()
                    .is_none_or(|p| p.aliases().binary_search(id).is_err())
        }) {
            return None;
        }
        slot.promotion_frame = None;
        if let Some(old) = slot.preview.take() {
            old.retire();
            for id in old.aliases() {
                self.claimed.remove(id);
            }
        }
        self.claimed
            .extend(next.aliases().iter().map(|&id| (id, key)));
        slot.preview = Some(next.clone());
        Some(next)
    }
    pub fn cancel_promotion(&mut self, key: StaticMeshCutScope) {
        if let Some(p) = self.slots.get_mut(&key).and_then(|s| {
            s.promotion_frame = None;
            s.preview.take()
        }) {
            p.retire();
            for id in p.aliases() {
                self.claimed.remove(id);
            }
        }
    }

    /// Issue only after validating this frame's authoritative root, target
    /// geometry and real images, ordinary delta bindings and standby assets.
    pub fn request_promotion(
        &mut self,
        key: StaticMeshCutScope,
        frame: u32,
        candidate: &StaticMeshPromotionCandidate,
    ) -> bool {
        let Some(slot) = self.slots.get_mut(&key) else {
            return false;
        };
        if candidate.0.withdrawn.load(Ordering::Acquire)
            || !slot.preview.as_ref().is_some_and(|p| p.same(candidate))
            || candidate
                .0
                .delta_watch
                .0
                .authority
                .withdrawn
                .load(Ordering::Acquire)
            || slot.packet.0.authority.withdrawn.load(Ordering::Acquire)
        {
            return false;
        }
        slot.promotion_frame = Some(frame);
        true
    }

    /// A missing request selects stock overlap for this footprint alone.
    pub fn request(
        &mut self,
        key: StaticMeshCutScope,
        intent: Option<StaticMeshPrimaryIntent>,
    ) -> bool {
        let Some(slot) = self.slots.get_mut(&key) else {
            return false;
        };
        if intent
            .as_ref()
            .is_some_and(|i| !i.matches_packet(&slot.packet))
        {
            return false;
        }
        slot.intent = intent;
        true
    }

    /// Release a departing footprint before the visibility check. The sparse
    /// managed-stock index restores the original entities even if another
    /// camera continues to own their managed marker.
    pub fn detach(&mut self, key: StaticMeshCutScope, selections: &mut CpuVisibilityScopes) {
        self.cancel_promotion(key);
        self.cancel_regional_successor(key);
        if let Some(old) = self.slots.remove(&key) {
            old.packet.withdraw_steady();
            for &id in old
                .complete
                .candidates()
                .iter()
                .chain(old.added.iter().flat_map(|s| s.candidates()))
            {
                self.claimed.remove(&MainEntity::from(id));
            }
            for id in &old.packet.0.aliases {
                self.claimed.remove(id);
            }
            selections.remove(key);
        }
    }
}

impl StaticMeshPrimaryPacket {
    pub(super) fn bind_scope(&self, scope: Scope) -> bool {
        *self.0.authority.scope.get_or_init(|| scope) == scope
    }
    pub(in crate::render::mesh) fn scope(&self) -> Option<StaticMeshCutScope> {
        self.0.authority.scope.get().copied().flatten()
    }
    pub(super) fn address(&self, eye: Entity) -> Address {
        (eye, self.0.authority.scope.get().copied().flatten())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_core_pipeline::core_3d::Opaque3d;
    #[test]
    fn staged_regional_cover_replaces_only_equal_current_routing() {
        use StaticMeshRangeFrontier::Parent;
        let mut world = World::new();
        let [a, b, c, stock] =
            std::array::from_fn::<_, 4, _>(|_| MainEntity::from(world.spawn_empty().id()));
        let basis = StaticMeshCoverageBasis::new(Box::new([StaticMeshCoverageSlab {
            identity: [1; 32],
            rows: core::num::NonZeroU32::new(4).unwrap(),
        }]))
        .unwrap();
        let packet = |serial, aliases: &[MainEntity], end, stocks: &[MainEntity]| {
            let rows = [StaticMeshCanonicalRows::new(
                &basis,
                Box::new([StaticMeshCanonicalRun {
                    slab: 0,
                    rows: 0..end,
                }]),
            )
            .unwrap()];
            StaticMeshPrimaryPacket::new_authoritative_regional(
                NonZeroU64::new(serial).unwrap(),
                stocks.iter().copied(),
                [serial as u8; 32],
                &rows,
                &rows,
                aliases
                    .iter()
                    .map(|&representative| StaticMeshRegionalBinding {
                        representative,
                        mesh: AssetId::default(),
                        material: AssetId::default(),
                        instance_rows: core::num::NonZeroU32::MIN,
                    }),
            )
            .unwrap()
        };
        let key = NonZeroU64::MIN;
        let old = packet(1, &[a, b], 4, &[]);
        let target = packet(2, &[b, c], 4, &[]);
        let mut cut = StaticMeshPrimaryCut::default();
        assert!(cut.install(key, old.clone()));
        let request = |p| StaticMeshPrimaryIntent::new(p, 1, Parent);
        assert!(!cut.request_regional_successor(key, request(&target)));
        old.0.regional_coverage_frame.store(1, Ordering::Release);
        let different_coverage = packet(3, &[c], 3, &[]);
        let different_routing = packet(4, &[c], 4, &[stock]);
        assert!(!cut.request_regional_successor(key, request(&different_coverage)));
        assert!(!cut.request_regional_successor(key, request(&different_routing)));
        assert!(cut.request_regional_successor(key, request(&target)));
        let slot = &cut.slots[&key];
        let staged = slot.successor.as_ref().unwrap();
        assert_eq!(staged.added.candidates(), &[c.id()]);
        assert_eq!(staged.removed.candidates(), &[a.id()]);
        assert!(Arc::ptr_eq(&slot.packet.0, &old.0));
        assert!(target.coverage_frame().is_none());
        cut.cancel_regional_successor(key);
        assert!(!cut.claimed.contains_key(&c));
        assert!(cut.request_regional_successor(key, request(&target)));
        cut.commit_regional_successor(key);
        assert!(Arc::ptr_eq(&cut.slots[&key].packet.0, &target.0));
        assert!(old.coverage_frame().is_none());
        assert!(!cut.claimed.contains_key(&a));
        assert_eq!(cut.claimed.get(&b), Some(&key));
        assert_eq!(cut.claimed.get(&c), Some(&key));
    }

    #[test]
    fn disjoint_roots_keep_current_sibling_and_stock_remainder_when_a_candidate_changes() {
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let [left, right, near, la, ra, new_alias] =
            std::array::from_fn(|_| MainEntity::from(world.spawn_empty().id()));
        let (a, b) = (NonZeroU64::MIN, NonZeroU64::new(2).unwrap());
        let packet = |source: Vec<MainEntity>, alias| {
            StaticMeshPrimaryPacket::with_tier_aliases(a, source, [], [alias]).unwrap()
        };
        let p = packet(vec![left], la);
        let sibling = packet(vec![right], ra);
        let full = CpuVisibilitySelection::new([left.id(), near.id()]);
        let mut cut = StaticMeshPrimaryCut::default();
        assert!(cut.install_partial(a, full.clone(), p.clone()));
        assert!(cut.install(b, sibling.clone()));
        assert!(!cut.install_partial(a, full.clone(), packet(vec![left], ra)));
        assert!(!cut.install(NonZeroU64::new(3).unwrap(), packet(vec![near], new_alias)));
        assert_eq!(cut.slots[&a].residual.candidates(), &[near.id()]);
        let view = RetainedViewEntity::new(eye.into(), None, 0);
        let mut rows = StaticMeshInstanceBuffers::default();
        let selected = Some(StaticMeshRangeFrontier::Parent);
        let current = |packet: &StaticMeshPrimaryPacket, selected| Current {
            view,
            eye,
            packet: packet.clone(),
            overlap: true,
            state: EyeState {
                selected,
                ..default()
            },
        };
        rows.primary.begin();
        rows.primary.update(current(&p, selected));
        rows.primary.update(current(&sibling, selected));
        rows.primary.finish();
        assert!(rows.primary_blocks::<Opaque3d>(Some(eye), left));
        assert!(rows.primary_blocks::<Opaque3d>(Some(eye), right));
        assert!(!rows.primary_blocks::<Opaque3d>(Some(eye), near));
        let wide = packet(vec![left, near], new_alias);
        assert!(cut.install_partial(a, full, wide.clone()));
        assert!(p.0.authority.withdrawn.load(Ordering::Acquire));
        assert!(!sibling.0.authority.withdrawn.load(Ordering::Acquire));
        rows.primary.begin();
        rows.primary.update(current(&wide, None));
        rows.primary.update(current(&sibling, selected));
        rows.primary.finish();
        assert!(
            !rows.primary_rebin_contains(view, &right) && !rows.primary_rebin_contains(view, &ra)
        );
        assert!(
            !rows.primary_blocks::<Opaque3d>(Some(eye), left)
                && !rows.primary_blocks::<Opaque3d>(Some(eye), near)
        );
        assert!(rows.primary_blocks::<Opaque3d>(Some(eye), new_alias));
        assert!(
            rows.primary_blocks::<Opaque3d>(Some(eye), right)
                && !rows.primary_blocks::<Opaque3d>(Some(eye), ra)
        );
    }
}
