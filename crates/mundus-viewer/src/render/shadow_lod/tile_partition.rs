//! Match current stock physical draws to complete, indexed cooked caster packets.

use super::{
    tile_coverage::ReceiverFootprint,
    tile_payload::{CasterGeometry, CasterKey, ShadowPagePayloads, ShadowPageSource},
};
use crate::stream::Stream;
use bevy::prelude::*;
use mundus_world::{PlacementPageId, Pose};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CookedDraw {
    pub page: PlacementPageId,
    pub mesh: AssetId<Mesh>,
    pub material: AssetId<StandardMaterial>,
    pub key: CasterKey,
    pub members: u32,
}

struct DrawMembers {
    // Any mixed or unacknowledged member leaves the entire physical draw stock.
    draw: Option<CookedDraw>,
    matched: u32,
}

/// Candidate ownership. The renderer must still prove that the exact GPU
/// buffers, alpha, per-view coverage and dynamic partition are ready.
pub(super) fn cooked_draw_partition(
    stream: &Stream,
    space: &str,
    root: Entity,
    eye: Entity,
    source: &ShadowPageSource,
    payloads: &ShadowPagePayloads,
    footprint: &ReceiverFootprint<'_>,
    scratch_limit: usize,
) -> Option<BTreeMap<Entity, CookedDraw>> {
    if !source.owns(payloads) || !payloads.coverage().owns_grid(footprint.grid()) {
        return None;
    }
    let mut pages = BTreeSet::new();
    for tile in footprint.tiles().iter() {
        for page in payloads.coverage().required_pages(tile).ok()? {
            pages.insert(page);
            if pages.len().checked_mul(size_of::<PlacementPageId>())? > scratch_limit {
                return None;
            }
        }
    }
    let page_bytes = pages.len().checked_mul(size_of::<PlacementPageId>())?;
    let draw_limit = scratch_limit.checked_sub(page_bytes)?
        / (size_of::<Entity>() + size_of::<DrawMembers>() + size_of::<CookedDraw>());
    let mut draws = BTreeMap::new();
    for page in pages {
        let packet = payloads.current_payload(page)?;
        // Off-eye and unloaded cooked pages remain in the atlas caster
        // catalog. They supply no currently confirmed stock draw ownership.
        let Some(members) =
            stream.cooked_shadow_members(space, root, source.placements(), page, eye)
        else {
            continue;
        };
        for member in members {
            let draw =
                member
                    .mesh
                    .zip(packet.caster(member.ordinal))
                    .and_then(|(mesh, (key, pose))| {
                        (matches!(key.geometry, CasterGeometry::Mesh(_))
                            && member.record.marker.is_none()
                            && source.caster_key(&member.record.base) == Some(key)
                            && pose_bits(pose) == pose_bits(member.record.pose))
                        .then_some(CookedDraw {
                            page,
                            mesh,
                            material: member.material,
                            key,
                            members: member.num_members,
                        })
                    });
            let entry = draws
                .entry(member.entity)
                .or_insert(DrawMembers { draw, matched: 0 });
            if entry.draw != draw {
                entry.draw = None;
            }
            entry.matched = entry.matched.checked_add(1)?;
            if draws.len() > draw_limit {
                return None;
            }
        }
    }
    Some(
        draws
            .into_iter()
            .filter_map(|(entity, entry)| {
                let draw = entry.draw?;
                (draw.members == entry.matched).then_some((entity, draw))
            })
            .collect(),
    )
}

fn pose_bits(pose: Pose) -> ([u32; 3], [u32; 4]) {
    (
        pose.translation.map(f32::to_bits),
        pose.rotation.map(f32::to_bits),
    )
}
