use super::Allocation;
use crate::config::texture_retention::TextureRetention;
use bevy::prelude::*;
use std::{
    collections::{BTreeMap, BTreeSet},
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
    Baseline,
    Recent,
}

impl Hold {
    pub(super) fn event(self) -> &'static str {
        match self {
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
