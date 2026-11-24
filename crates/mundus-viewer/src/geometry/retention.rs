use super::{FrameBudget, Instant, Loaded, MeshStream, RetainedDetail, Tier};

impl MeshStream {
    fn take_retained(&mut self, slot: usize) -> Loaded {
        let loaded = self.retained.remove(&slot).expect("retained detail").loaded;
        self.retained_bytes -= loaded.allocation.bytes;
        loaded
    }

    /// Drop the oldest standby handles first. Their bytes remain charged to
    /// the GPU budget until the render mesh and both allocator slices vanish.
    pub(super) fn release_retained_bytes(&mut self, bytes: u64) {
        self.trim_retained(bytes, false);
    }

    fn trim_retained(&mut self, bytes: u64, preserve_shadow: bool) {
        if bytes == 0 {
            return;
        }
        let target = self.retained_bytes.saturating_sub(bytes);
        // Demand may reverse for several slots in the same frame. Their exact
        // warm targets are active work even before reconcile promotes them.
        let mut victims: Vec<_> =
            self.retained
                .iter()
                .filter(|(slot, entry)| {
                    !self.demand.get(slot).is_some_and(|d| {
                        d.spatial && d.level() == entry.loaded.allocation.tier.level
                    })
                })
                .map(|(&slot, entry)| (entry.since, slot))
                .collect();
        victims.sort_unstable();
        for (_, slot) in victims {
            if self.retained_bytes <= target {
                break;
            }
            let old = self.take_retained(slot);
            if preserve_shadow {
                self.demote_or_retire(old, "retire_retained");
            } else {
                self.retire(old, "retire_retained");
            }
        }
    }

    /// Displace the previous *active* detail only after its replacement (or
    /// the pinned coarse) is confirmed. Standby never causes a read or upload.
    pub(super) fn displace_detail(&mut self, previous: Tier) {
        let r = self.live[&previous].allocation;
        let slot = previous.slot;
        if r.bytes > self.retained_budget || !self.demand.get(&slot).is_some_and(|d| d.spatial) {
            let old = self.live.remove(&previous).expect("previous detail");
            self.demote_or_retire(old, "retire");
            return;
        }
        if self.retained.contains_key(&slot) {
            let old = self.take_retained(slot);
            self.demote_or_retire(old, "retire_retained");
        }
        let room = self.retained_budget - r.bytes;
        self.trim_retained(self.retained_bytes.saturating_sub(room), true);
        let old = self.live.remove(&previous).expect("previous detail");
        if self.retained_bytes > room {
            self.demote_or_retire(old, "retire");
            return;
        }
        let id = old.mesh.id();
        self.retained_bytes += r.bytes;
        self.retained.insert(
            slot,
            RetainedDetail {
                loaded: old,
                since: self.frame,
            },
        );
        self.note("retain", previous, Some(r), Some(id), 0, None);
    }

    pub(super) fn publish_confirmed(&mut self, next: Loaded, transfer: Option<&str>) {
        let r = next.allocation;
        let tier = r.tier;
        let id = next.mesh.id();
        let old = self.active(tier.slot).map(|l| l.allocation.tier);
        self.mark_full_detail_change(tier);
        self.live.insert(tier, next);
        if let Some(event) = transfer {
            self.note(event, tier, Some(r), Some(id), 0, None);
        }
        if let Some(previous) = old.filter(|t| t.level != self.coarse(t.slot)) {
            self.displace_detail(previous);
        }
        let event = match old {
            None => "bind",
            Some(t) if tier.level < t.level => "upgrade",
            Some(_) => "downgrade",
        };
        self.note_current(tier.slot, event);
    }

    pub(super) fn reuse_detail(&mut self, slot: usize) {
        let mut next = self.take_retained(slot);
        next.allocation.owner = super::shadow::Owner::Visible;
        self.publish_confirmed(next, Some("reuse"));
        self.held.remove(&slot);
    }

    pub(super) fn reconcile_retained(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        // A room or batch admission change can remove the last spatial draw
        // independently of the slot's requested level.
        let changes: Vec<_> = self
            .retained
            .iter()
            .filter_map(|(&slot, entry)| {
                let allocation = entry.loaded.allocation;
                if allocation.owner == super::shadow::Owner::MainDetail
                    && !allocation.authored_bytes_current
                {
                    return Some((slot, false));
                }
                match self.demand.get(&slot) {
                    Some(d) if d.spatial && d.level() == allocation.tier.level => {
                        Some((slot, true))
                    }
                    Some(d) if d.spatial => None,
                    _ => Some((slot, false)),
                }
            })
            .collect();
        for (slot, reuse) in changes {
            // A prior promotion may displace an older standby to stay under cap.
            if self.retained.contains_key(&slot) {
                if reuse {
                    self.transfer_ready(slot, Self::reuse_detail, budget);
                } else {
                    let old = self.take_retained(slot);
                    if old.allocation.owner != super::shadow::Owner::MainDetail
                        || old.allocation.authored_bytes_current
                    {
                        self.demote_or_retire(old, "retire_retained");
                    } else {
                        self.retire(old, "retire_retained");
                    }
                }
            }
        }
    }
}
