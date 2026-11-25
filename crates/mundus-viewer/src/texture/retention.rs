use super::Allocation;
use crate::config::texture_retention::TextureRetention;
use bevy::prelude::*;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};

#[derive(Default)]
pub(super) struct RoomTextures {
    owner: Option<(Entity, u64)>,
    binding_revision: u64,
    slots: BTreeMap<usize, TextureOwners>,
}

#[derive(Default)]
struct TextureOwners {
    main: bool,
    materials: BTreeSet<AssetId<StandardMaterial>>,
}

impl RoomTextures {
    pub(super) fn has_owner(&self) -> bool {
        self.owner.is_some()
    }

    pub(super) fn select(
        &mut self,
        source: Option<(Entity, u64, u64)>,
        bindings: impl IntoIterator<Item = (usize, bool, AssetId<StandardMaterial>)>,
        resident: &mut BTreeMap<usize, Allocation>,
    ) {
        let owner = source.map(|(root, revision, _)| (root, revision));
        if self.owner != owner {
            resident
                .values_mut()
                .for_each(|tail| tail.last_main_use = None);
        } else if source.is_none_or(|(_, _, revision)| revision == self.binding_revision) {
            return;
        }
        self.owner = owner;
        self.slots.clear();
        if let Some((_, _, revision)) = source {
            self.binding_revision = revision;
            for (slot, main, material) in bindings {
                let owners = self.slots.entry(slot).or_default();
                owners.main |= main;
                owners.materials.insert(material);
            }
        }
    }

    pub(super) fn contains(&self, slot: usize) -> bool {
        self.slots.get(&slot).is_some_and(|owners| owners.main)
    }

    pub(super) fn opaque(&self, slot: usize, materials: &Assets<StandardMaterial>) -> bool {
        self.slots.get(&slot).is_some_and(|owners| {
            // All live bindings see the same slot, including portal materials.
            owners.materials.iter().all(|id| {
                materials
                    .get(*id)
                    .is_some_and(|material| material.alpha_mode == AlphaMode::Opaque)
            })
        })
    }
}

pub(super) struct RetentionFrame<'a> {
    pub(super) settings: TextureRetention,
    pub(super) now: Duration,
    pub(super) materials: &'a Assets<StandardMaterial>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Hold {
    Bound,
    Baseline,
    Recent,
}

impl Hold {
    pub(super) fn event(self) -> &'static str {
        match self {
            Self::Bound => "texture_bound_hold",
            Self::Recent => "texture_recent_hold",
            Self::Baseline => "texture_baseline_hold",
        }
    }
}

#[derive(Default)]
pub(super) struct HeldTextures {
    // Hottest first. Pressure removes coldest first.
    pub(super) slots: Vec<(usize, Hold)>,
    pub(super) bytes: u64,
    pub(super) nonterminal: usize,
}

impl HeldTextures {
    pub(super) fn push(&mut self, tail: &Allocation, hold: Hold) {
        self.slots.push((tail.tier.slot, hold));
        self.bytes += tail.tier.bytes;
        self.nonterminal += usize::from(!tail.tier.terminal);
    }

    pub(super) fn append(&mut self, mut other: Self) {
        self.slots.append(&mut other.slots);
        self.bytes += other.bytes;
        self.nonterminal += other.nonterminal;
    }
}

type TextureTier = (usize, u32);
type ReclaimOrder = (u64, Reverse<u64>, TextureTier);

/// Valid unbound tails. These own the original GPU lease while they are reusable.
#[derive(Default)]
pub(super) struct StandbyTextures {
    tiers: BTreeMap<TextureTier, (ReclaimOrder, Allocation)>,
    reclaim: BTreeSet<ReclaimOrder>,
    images: HashMap<AssetId<Image>, TextureTier>,
    pub(super) bytes: u64,
}

impl StandbyTextures {
    pub(super) fn contains(&self, slot: usize, mip: u32) -> bool {
        self.tiers.contains_key(&(slot, mip))
    }

    pub(super) fn first_mip(&self, slot: usize) -> Option<u32> {
        self.tiers
            .range((slot, 0)..=(slot, u32::MAX))
            .next()
            .map(|(&(_, mip), _)| mip)
    }

    /// The smallest allocation that already covers the requested quality.
    pub(super) fn sufficient_mip(&self, slot: usize, requested: u32) -> Option<u32> {
        self.tiers
            .range((slot, 0)..=(slot, requested))
            .next_back()
            .map(|(&(_, mip), _)| mip)
    }

    pub(super) fn insert(&mut self, allocation: Allocation, frame: u64) -> Option<Allocation> {
        let key = (allocation.tier.slot, allocation.tier.mip);
        let previous = self.remove(key.0, key.1);
        let age = (frame, Reverse(allocation.tier.bytes), key);
        self.reclaim.insert(age);
        self.images.insert(allocation.image.id(), key);
        self.bytes += allocation.tier.bytes;
        self.tiers.insert(key, (age, allocation));
        previous
    }

    pub(super) fn remove(&mut self, slot: usize, mip: u32) -> Option<Allocation> {
        let (age, allocation) = self.tiers.remove(&(slot, mip))?;
        self.reclaim.remove(&age);
        self.images.remove(&allocation.image.id());
        self.bytes -= allocation.tier.bytes;
        Some(allocation)
    }

    pub(super) fn remove_image(&mut self, id: AssetId<Image>) -> Option<Allocation> {
        let &(slot, mip) = self.images.get(&id)?;
        self.remove(slot, mip)
    }

    pub(super) fn reclaim(&mut self) -> Option<Allocation> {
        let &(_, _, (slot, mip)) = self.reclaim.first()?;
        self.remove(slot, mip)
    }
}
