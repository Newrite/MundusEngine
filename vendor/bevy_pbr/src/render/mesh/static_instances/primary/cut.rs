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

/// One independently prepared representation of a live regional footprint.
pub(super) struct RegionalSuccessor {
    pub(super) intent: StaticMeshPrimaryIntent,
    pub(super) added: CpuVisibilitySelection,
    pub(super) removed: CpuVisibilitySelection,
    pub(super) staged: CpuVisibilitySelection,
    pub(super) routing: Option<StockRoutingDelta>,
    pub(super) per_tree: Option<StaticMeshSubmittedCover>,
}

#[derive(Clone)]
pub(super) struct StockRoutingDelta {
    pub(super) complete: CpuVisibilitySelection,
    pub(super) residual: CpuVisibilitySelection,
    pub(super) added: CpuVisibilitySelection,
    pub(super) removed: CpuVisibilitySelection,
    pub(super) covered_added: CpuVisibilitySelection,
    pub(super) covered_removed: CpuVisibilitySelection,
    pub(super) transfer: Option<Arc<RegionalStockTransfer>>,
}

pub(super) struct RegionalStockTransfer {
    pub(super) release: Box<[StaticMeshStockCoverage]>,
    pub(super) absorb: Box<[StaticMeshStockCoverage]>,
    pub(super) release_ids: MainEntityHashSet,
    pub(super) absorb_ids: MainEntityHashSet,
}

impl RegionalSuccessor {
    fn added_claims(&self) -> impl Iterator<Item = MainEntity> + '_ {
        self.added
            .candidates()
            .iter()
            .chain(
                self.routing
                    .iter()
                    .flat_map(|routing| routing.added.candidates()),
            )
            .map(|&id| id.into())
    }
}

impl StaticMeshPrimaryCut {
    /// Nominate the current same-coverage successor without changing ownership.
    /// Common aliases retain their phase and model records while the new ones warm.
    pub fn request_regional_successor(
        &mut self,
        key: StaticMeshCutScope,
        intent: StaticMeshPrimaryIntent,
    ) -> bool {
        self.request_successor_inner(key, intent, None, None)
    }

    /// Stage a new per-tree allocation over the same complete source roster.
    /// The renderer requires the exact live physical incumbent before committing.
    pub fn request_per_tree_successor(
        &mut self,
        key: StaticMeshCutScope,
        intent: StaticMeshPrimaryIntent,
        incumbent: &StaticMeshSubmittedCover,
    ) -> bool {
        self.request_successor_inner(key, intent, None, Some(incumbent))
    }

    /// Stage a newly authenticated physical stock roster under the same logical cover.
    /// The caller attaches `StaticMeshRegionalDonor` to new donor entities before
    /// extraction and authenticates the complete candidate list against the incumbent.
    /// The extraction guard commits after omitted stock draws have retired from the
    /// main world. The successor packet's coverage frame acknowledges the transfer.
    pub fn request_regional_routing_successor(
        &mut self,
        key: StaticMeshCutScope,
        incumbent: NonZeroU64,
        intent: StaticMeshPrimaryIntent,
        complete: CpuVisibilitySelection,
    ) -> bool {
        self.request_regional_stock_successor(key, incumbent, intent, complete, None)
    }

    /// Transfer exactly the canonical difference between two authoritative covers
    /// on the same source basis. Released draws become ordinary residuals. Any
    /// newly published release must carry an incumbent donor hold. Absorbed draws
    /// come from the incumbent's ordinary residual or the unclaimed remainder.
    /// The application owns exact whole-draw mappings and keeps both sides resident
    /// through receipt.
    /// Refresh the same candidate's per-frame intent with `request_regional_successor`.
    pub fn request_regional_mixed_successor(
        &mut self,
        key: StaticMeshCutScope,
        incumbent: NonZeroU64,
        intent: StaticMeshPrimaryIntent,
        complete: CpuVisibilitySelection,
        release: Box<[StaticMeshStockCoverage]>,
        absorb: Box<[StaticMeshStockCoverage]>,
    ) -> bool {
        let release_ids: MainEntityHashSet = release.iter().map(|draw| draw.draw).collect();
        let absorb_ids: MainEntityHashSet = absorb.iter().map(|draw| draw.draw).collect();
        if release_ids.len() != release.len() || absorb_ids.len() != absorb.len() {
            return false;
        }
        self.request_regional_stock_successor(
            key,
            incumbent,
            intent,
            complete,
            Some(Arc::new(RegionalStockTransfer {
                release,
                absorb,
                release_ids,
                absorb_ids,
            })),
        )
    }

    fn request_regional_stock_successor(
        &mut self,
        key: StaticMeshCutScope,
        incumbent: NonZeroU64,
        intent: StaticMeshPrimaryIntent,
        complete: CpuVisibilitySelection,
        transfer: Option<Arc<RegionalStockTransfer>>,
    ) -> bool {
        let Some(slot) = self
            .slots
            .get(&key)
            .filter(|slot| slot.packet.generation() == incumbent)
        else {
            return false;
        };
        if let Some(staged) = &slot.successor
            && intent.matches_packet(&staged.intent.packet)
        {
            if !staged.routing.as_ref().is_some_and(|routing| {
                routing.transfer.is_none()
                    && transfer.is_none()
                    && (routing.complete.same_selection(&complete)
                        || routing.complete.candidates() == complete.candidates())
            }) {
                return false;
            }
            return self.request_successor_inner(key, intent, None, None);
        }
        let next = &intent.packet.0.sources;
        let old = &slot.packet.0.sources;
        let contains = |id: MainEntity| complete.candidates().binary_search(&id.id()).is_ok();
        let was_residual =
            |id: MainEntity| slot.residual.candidates().binary_search(&id.id()).is_ok();
        if slot.residual.candidates().iter().any(|&id| {
            let id = MainEntity::from(id);
            next.contains(&id)
                && !transfer
                    .as_ref()
                    .is_some_and(|stock| stock.absorb_ids.contains(&id))
        }) || next.iter().any(|&id| !contains(id))
        {
            return false;
        }
        if let Some(stock) = &transfer {
            if stock
                .release_ids
                .iter()
                .any(|&id| !contains(id) || next.contains(&id) || was_residual(id))
                || stock.absorb_ids.iter().any(|&id| {
                    !next.contains(&id)
                        || old.contains(&id)
                        || (!was_residual(id)
                            && (slot.packet.0.aliases.binary_search(&id).is_ok()
                                || self.claimed.contains_key(&id)))
                })
            {
                return false;
            }
        }
        let covered_added = CpuVisibilitySelection::new(next.difference(old).map(|id| id.id()));
        let covered_removed = CpuVisibilitySelection::new(old.difference(next).map(|id| id.id()));
        if covered_removed.candidates().iter().any(|&id| {
            contains(id.into())
                && !transfer
                    .as_ref()
                    .is_some_and(|stock| stock.release_ids.contains(&MainEntity::from(id)))
        }) {
            return false;
        }
        let added = selection_difference(&complete, &slot.complete);
        // Extraction checks that all removed stock identities have retired.
        let removed = selection_difference(&slot.complete, &complete);
        if added.candidates().iter().any(|&id| {
            self.claimed
                .get(&MainEntity::from(id))
                .is_some_and(|&owner| owner != key)
                || slot.packet.0.aliases.binary_search(&id.into()).is_ok()
        }) {
            return false;
        }
        let residual = if transfer.is_none()
            && complete.candidates().len() - next.len() == slot.residual.candidates().len()
            && removed
                .candidates()
                .iter()
                .all(|&id| !was_residual(id.into()))
        {
            slot.residual.clone()
        } else {
            CpuVisibilitySelection::new(
                complete
                    .candidates()
                    .iter()
                    .copied()
                    .filter(|&id| !next.contains(&MainEntity::from(id))),
            )
        };
        self.request_successor_inner(
            key,
            intent,
            Some(StockRoutingDelta {
                complete,
                residual,
                added,
                removed,
                covered_added,
                covered_removed,
                transfer,
            }),
            None,
        )
    }

    fn request_successor_inner(
        &mut self,
        key: StaticMeshCutScope,
        intent: StaticMeshPrimaryIntent,
        routing: Option<StockRoutingDelta>,
        per_tree: Option<&StaticMeshSubmittedCover>,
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
            match (&mut staged.per_tree, per_tree) {
                (Some(old), Some(current))
                    if current.eye() == old.eye()
                        && current.frontier() == Parent
                        && Arc::ptr_eq(&current.packet().0, &slot.packet.0) =>
                {
                    *old = current.clone();
                }
                (None, None) => {}
                _ => return false,
            }
            staged.intent = intent;
            return true;
        }
        let old = &slot.packet;
        let next = &intent.packet;
        let coverage_matches = match per_tree {
            Some(receipt) => {
                Arc::ptr_eq(&receipt.packet().0, &old.0)
                    && receipt.frontier() == Parent
                    && old.0.tier_aliases.is_none()
                    && next.0.tier_aliases.is_none()
                    && old.regional_coverage(Parent).is_none()
                    && next.regional_coverage(Parent).is_none()
                    && old
                        .0
                        .canonical_stock
                        .as_ref()
                        .zip(next.0.canonical_stock.as_ref())
                        .is_some_and(|(active, target)| {
                            active.certifies(receipt) && active.same_whole_draws(target)
                        })
                    && old.0.aliases != next.0.aliases
            }
            None => {
                old.coverage_frame().is_some()
                    && next.is_authoritative_regional()
                    && old
                        .regional_coverage(Parent)
                        .zip(next.regional_coverage(Parent))
                        .is_some_and(|(old, next)| {
                            if let Some(stock) = routing.as_ref().and_then(|r| r.transfer.as_ref())
                            {
                                old.transfers(next, &stock.release, &stock.absorb)
                            } else {
                                old.same_authority(next)
                            }
                        })
            }
        };
        if slot.preview.is_some()
            || slot.added.is_some()
            || next.generation() <= old.generation()
            || next.same_source(old)
            || (routing.is_none() && next.0.sources != old.0.sources)
            || !coverage_matches
            || next.0.aliases.iter().any(|id| {
                self.claimed.get(id).is_some_and(|&owner| owner != key)
                    || slot.complete.candidates().binary_search(&id.id()).is_ok()
                    || routing
                        .as_ref()
                        .is_some_and(|r| r.complete.candidates().binary_search(&id.id()).is_ok())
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
        let staged = routing
            .as_ref()
            .and_then(|r| r.transfer.as_ref())
            .filter(|transfer| !transfer.release.is_empty())
            .map_or_else(
                || added.clone(),
                |transfer| {
                    CpuVisibilitySelection::new(
                        added.candidates().iter().copied().chain(
                            transfer
                                .release
                                .iter()
                                .filter(|draw| old.0.sources.contains(&draw.draw))
                                .map(|draw| draw.draw.id()),
                        ),
                    )
                },
            );
        self.cancel_regional_successor(key);
        let successor = RegionalSuccessor {
            intent,
            added,
            removed,
            staged,
            routing,
            per_tree: per_tree.cloned(),
        };
        self.claimed
            .extend(successor.added_claims().map(|id| (id, key)));
        self.slots.get_mut(&key).unwrap().successor = Some(successor);
        true
    }

    pub fn cancel_regional_successor(&mut self, key: StaticMeshCutScope) {
        if let Some(staged) = self.slots.get_mut(&key).and_then(|s| s.successor.take()) {
            for id in staged.added_claims() {
                self.claimed.remove(&id);
            }
        }
    }

    pub(super) fn commit_regional_successor(&mut self, key: StaticMeshCutScope) {
        let slot = self.slots.get_mut(&key).unwrap();
        let staged = slot.successor.take().unwrap();
        for &id in staged.removed.candidates() {
            self.claimed.remove(&MainEntity::from(id));
        }
        if let Some(routing) = staged.routing {
            for &id in routing.removed.candidates() {
                self.claimed.remove(&MainEntity::from(id));
            }
            slot.complete = routing.complete;
            slot.residual = routing.residual;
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
                for id in staged.added_claims() {
                    self.claimed.remove(&id);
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
                for source in old
                    .complete
                    .candidates()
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

fn selection_difference(
    a: &CpuVisibilitySelection,
    b: &CpuVisibilitySelection,
) -> CpuVisibilitySelection {
    CpuVisibilitySelection::new(
        a.candidates()
            .iter()
            .copied()
            .filter(|id| b.candidates().binary_search(id).is_err()),
    )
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
    fn per_tree_successor_keeps_shared_aliases_and_rejects_another_whole_draw_mapping() {
        use StaticMeshRangeFrontier::Parent;

        let mut world = World::new();
        let [eye, original, old_alias, shared, new_alias, ordinary] =
            std::array::from_fn(|_| world.spawn_empty().id());
        let key = NonZeroU64::MIN;
        let basis = StaticMeshCoverageBasis::new(Box::new([StaticMeshCoverageSlab {
            identity: [11; 32],
            rows: std::num::NonZeroU32::new(2).unwrap(),
        }]))
        .unwrap();
        let canonical = |rows| {
            StaticMeshCanonicalRows::new(
                &basis,
                Box::new([StaticMeshCanonicalRun { slab: 0, rows }]),
            )
            .unwrap()
        };
        let material = AssetId::<StandardMaterial>::default();
        let packet = |generation, a: Entity, rows| {
            StaticMeshPrimaryPacket::new(
                NonZeroU64::new(generation).unwrap(),
                [original.into()],
                [a.into(), shared.into()],
            )
            .unwrap()
            .with_stock_roster(
                StaticMeshStockRoster::new(Box::new([StaticMeshStockCoverage {
                    draw: original.into(),
                    material,
                    rows: canonical(rows),
                }]))
                .unwrap(),
            )
            .unwrap()
        };
        let old = packet(1, old_alias, 0..1);
        let wrong = packet(2, new_alias, 1..2);
        let successor = packet(3, new_alias, 0..1);
        let canonical = canonical(0..1);
        let measured = StaticMeshSubmittedCover::from_draws(
            std::sync::Weak::new(),
            eye,
            1,
            Parent,
            &old,
            &basis,
            [(material, &canonical)],
        )
        .unwrap();
        let mut cut = StaticMeshPrimaryCut::default();

        assert!(cut.install_partial(
            key,
            CpuVisibilitySelection::new([original, ordinary]),
            old.clone()
        ));
        assert!(!cut.request_per_tree_successor(
            key,
            StaticMeshPrimaryIntent::new(&wrong, 2, Parent),
            &measured
        ));
        assert!(cut.request_per_tree_successor(
            key,
            StaticMeshPrimaryIntent::new(&successor, 2, Parent),
            &measured
        ));
        let staged = cut.slots[&key].successor.as_ref().unwrap();
        assert_eq!(staged.added.candidates(), &[new_alias]);
        assert_eq!(staged.removed.candidates(), &[old_alias]);
        assert_eq!(staged.staged.candidates(), &[new_alias]);
        assert!(staged.routing.is_none());
        assert_eq!(cut.slots[&key].residual.candidates(), &[ordinary]);
        cut.cancel_regional_successor(key);
        assert_eq!(cut.claimed.get(&MainEntity::from(shared)), Some(&key));
        assert!(!cut.claimed.contains_key(&MainEntity::from(new_alias)));
        assert!(cut.request_per_tree_successor(
            key,
            StaticMeshPrimaryIntent::new(&successor, 3, Parent),
            &measured
        ));
        cut.commit_regional_successor(key);
        assert_eq!(cut.claimed.get(&MainEntity::from(shared)), Some(&key));
        assert_eq!(cut.claimed.get(&MainEntity::from(new_alias)), Some(&key));
        assert!(!cut.claimed.contains_key(&MainEntity::from(old_alias)));
        assert_eq!(cut.slots[&key].residual.candidates(), &[ordinary]);
        assert!(old.0.authority.withdrawn.load(Ordering::Acquire));
        assert_eq!(successor.completed_frontier(), None);
        assert_eq!(successor.coverage_frame(), None);
    }

    #[test]
    fn mixed_regional_successor_requires_exact_stock_on_both_sides() {
        use StaticMeshRangeFrontier::Parent;
        use bevy_core_pipeline::core_3d::Opaque3d;
        use core::num::NonZeroU32;

        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let alias: MainEntity = world.spawn_empty().id().into();
        let exposed: MainEntity = world.spawn_empty().id().into();
        let absorbed: MainEntity = world.spawn_empty().id().into();
        let unclaimed: MainEntity = world.spawn_empty().id().into();
        let unchanged: MainEntity = world.spawn_empty().id().into();
        let basis = StaticMeshCoverageBasis::new(Box::new([StaticMeshCoverageSlab {
            identity: [1; 32],
            rows: NonZeroU32::new(8).unwrap(),
        }]))
        .unwrap();
        let canonical = |rows| {
            StaticMeshCanonicalRows::new(
                &basis,
                Box::new([StaticMeshCanonicalRun { slab: 0, rows }]),
            )
            .unwrap()
        };
        let packet = |generation, sources: Vec<MainEntity>, rows| {
            let cover = [canonical(rows)];
            StaticMeshPrimaryPacket::new_authoritative_regional(
                NonZeroU64::new(generation).unwrap(),
                sources,
                [2; 32],
                &cover,
                &cover,
                [StaticMeshRegionalBinding {
                    representative: alias,
                    mesh: AssetId::default(),
                    material: AssetId::default(),
                    instance_rows: NonZeroU32::MIN,
                }],
            )
            .unwrap()
        };
        let incumbent = packet(1, vec![exposed], 0..5);
        let next = packet(2, vec![absorbed, unclaimed], 3..8);
        let witness = |draw, rows| StaticMeshStockCoverage {
            draw,
            material: AssetId::default(),
            rows: canonical(rows),
        };
        let members = CpuVisibilitySelection::new([exposed.id(), absorbed.id(), unchanged.id()]);
        let mut cut = StaticMeshPrimaryCut::default();
        let key = NonZeroU64::MIN;
        assert!(cut.install_partial(key, members.clone(), incumbent.clone()));
        incumbent
            .0
            .regional_coverage_frame
            .store(1, Ordering::Release);
        let stage = |cut: &mut StaticMeshPrimaryCut, release, absorb| {
            cut.request_regional_mixed_successor(
                key,
                incumbent.generation(),
                StaticMeshPrimaryIntent::new(&next, 1, Parent),
                CpuVisibilitySelection::new([
                    exposed.id(),
                    absorbed.id(),
                    unchanged.id(),
                    unclaimed.id(),
                ]),
                release,
                absorb,
            )
        };
        assert!(!stage(
            &mut cut,
            Box::new([witness(exposed, 1..4)]),
            Box::new([witness(absorbed, 5..7), witness(unclaimed, 7..8)]),
        ));
        assert!(!stage(
            &mut cut,
            Box::new([witness(exposed, 0..3)]),
            Box::new([witness(unchanged, 5..8)]),
        ));
        assert!(!stage(
            &mut cut,
            Box::new([witness(exposed, 0..3)]),
            Box::new([])
        ));
        assert!(stage(
            &mut cut,
            Box::new([witness(exposed, 0..3)]),
            Box::new([witness(absorbed, 5..7), witness(unclaimed, 7..8)]),
        ));
        assert!(
            cut.slots[&key]
                .residual
                .candidates()
                .contains(&absorbed.id())
        );

        let view = RetainedViewEntity::new(eye.into(), None, 0);
        let current = |packet| Current {
            view,
            eye,
            packet,
            overlap: false,
            state: EyeState {
                leased: Some(Parent),
                ..default()
            },
        };
        let mut rows = StaticMeshInstanceBuffers::default();
        rows.primary.begin();
        rows.primary.update(current(incumbent.clone()));
        rows.primary
            .set_successor((eye, Some(key)), view, cut.slots[&key].successor.as_ref());
        rows.primary.finish();
        assert!(rows.primary_source_witness(view, exposed));
        assert!(rows.primary_blocks::<Opaque3d>(Some(eye), exposed));
        assert!(!rows.primary_blocks::<Opaque3d>(Some(eye), absorbed));
        assert!(!rows.primary_blocks::<Opaque3d>(Some(eye), unclaimed));

        cut.commit_regional_successor(key);
        assert!(
            cut.slots[&key]
                .residual
                .candidates()
                .contains(&exposed.id())
        );
        assert!(
            cut.slots[&key]
                .residual
                .candidates()
                .contains(&unchanged.id())
        );
        assert!(
            !cut.slots[&key]
                .residual
                .candidates()
                .contains(&absorbed.id())
        );
        next.0.regional_coverage_frame.store(2, Ordering::Release);
        rows.primary.begin();
        rows.primary.update(current(next));
        rows.primary.set_successor((eye, Some(key)), view, None);
        rows.primary.finish();
        assert!(!rows.primary_blocks::<Opaque3d>(Some(eye), exposed));
        assert!(rows.primary_blocks::<Opaque3d>(Some(eye), absorbed));
        assert!(rows.primary_blocks::<Opaque3d>(Some(eye), unclaimed));
        assert!(rows.primary_rebin_contains(view, &unclaimed));
        assert!(!rows.primary_rebin_contains(view, &unchanged));
        assert!(!rows.primary_rebin_contains(view, &alias));
    }

    #[test]
    fn donor_routing_change_keeps_residual_and_uses_the_incumbent_receipt() {
        use StaticMeshRangeFrontier::Parent;
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let [alias, residual, donor] =
            std::array::from_fn(|_| MainEntity::from(world.spawn_empty().id()));
        let basis = StaticMeshCoverageBasis::new(Box::new([StaticMeshCoverageSlab {
            identity: [1; 32],
            rows: core::num::NonZeroU32::MIN,
        }]))
        .unwrap();
        let cover = [StaticMeshCanonicalRows::new(
            &basis,
            Box::new([StaticMeshCanonicalRun {
                slab: 0,
                rows: 0..1,
            }]),
        )
        .unwrap()];
        let packet = |generation, sources| {
            StaticMeshPrimaryPacket::new_authoritative_regional(
                NonZeroU64::new(generation).unwrap(),
                sources,
                [2; 32],
                &cover,
                &cover,
                [StaticMeshRegionalBinding {
                    representative: alias,
                    mesh: AssetId::default(),
                    material: AssetId::default(),
                    instance_rows: core::num::NonZeroU32::MIN,
                }],
            )
            .unwrap()
        };
        let incumbent = packet(1, Vec::new());
        let next = packet(2, vec![donor]);
        let key = NonZeroU64::MIN;
        let mut cut = StaticMeshPrimaryCut::default();
        assert!(cut.install_partial(
            key,
            CpuVisibilitySelection::new([residual.id()]),
            incumbent.clone()
        ));
        incumbent
            .0
            .regional_coverage_frame
            .store(1, Ordering::Release);
        let stage = |cut: &mut StaticMeshPrimaryCut, id, members| {
            cut.request_regional_routing_successor(
                key,
                id,
                StaticMeshPrimaryIntent::new(&next, 1, Parent),
                CpuVisibilitySelection::new(members),
            )
        };
        assert!(!stage(
            &mut cut,
            next.generation(),
            vec![residual.id(), donor.id()]
        ));
        assert!(!stage(
            &mut cut,
            incumbent.generation(),
            vec![residual.id()]
        ));
        assert!(stage(
            &mut cut,
            incumbent.generation(),
            vec![residual.id(), donor.id()]
        ));
        assert!(!cut.slots[&key].complete.candidates().contains(&donor.id()));

        let view = RetainedViewEntity::new(eye.into(), None, 0);
        let current = |packet: StaticMeshPrimaryPacket| Current {
            eye,
            view,
            packet,
            overlap: false,
            state: EyeState {
                leased: Some(Parent),
                ..default()
            },
        };
        let hold = StaticMeshRegionalDonor::new(eye, &incumbent).unwrap();
        let mut gpu = StaticMeshInstanceBuffers::default();
        gpu.primary.begin();
        gpu.primary.update(current(incumbent.clone()));
        gpu.primary
            .set_successor((eye, Some(key)), view, cut.slots[&key].successor.as_ref());
        gpu.primary.stage_donor(donor, &hold);
        gpu.primary.finish();
        assert!(gpu.authoritative_source_covered(view, donor));
        assert!(gpu.primary_blocks::<Opaque3d>(Some(eye), donor));
        assert!(!gpu.primary_blocks::<Shadow>(Some(eye), donor));
        assert!(!gpu.primary_blocks::<Opaque3d>(Some(eye), residual));

        cut.commit_regional_successor(key);
        assert!(cut.slots[&key].complete.candidates().contains(&donor.id()));
        assert_eq!(cut.slots[&key].residual.candidates(), &[residual.id()]);
        next.0.regional_coverage_frame.store(2, Ordering::Release);
        gpu.primary.begin();
        gpu.primary.update(current(next.clone()));
        gpu.primary.set_successor((eye, Some(key)), view, None);
        gpu.primary.stage_donor(donor, &hold);
        gpu.primary.finish();
        assert!(gpu.authoritative_source_covered(view, donor));
        assert!(!gpu.primary_rebin_contains(view, &residual));
        assert!(!gpu.primary_rebin_contains(view, &alias));

        next.clear_receipts();
        let mut fallback = current(next);
        fallback.state.leased = None;
        gpu.primary.begin();
        gpu.primary.update(fallback);
        gpu.primary.stage_donor(donor, &hold);
        gpu.primary.finish();
        assert!(!gpu.authoritative_source_covered(view, donor));
        assert!(!gpu.primary_blocks::<Opaque3d>(Some(eye), donor));
    }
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
