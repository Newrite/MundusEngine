use super::*;

/// Spatial contributions from one accepted package profile. Room-local IDs
/// are projection addresses. The typed placement key lives in the locator.
pub struct PlacementProjection {
    world: String,
    known_rooms: BTreeSet<String>,
    rooms: BTreeMap<String, ProjectedRoom>,
}

pub(super) type ProjectedRoom = BTreeMap<String, ProjectedOverride>;

pub(super) struct ProjectedOverride {
    pub stamp: Stamp,
    pub canonical: bool,
    pub change: PlacementOverride,
}

impl PlacementProjection {
    pub fn new(world: &NativeWorld) -> Self {
        Self {
            world: world.id.clone(),
            known_rooms: world.spaces.iter().map(|space| space.id.clone()).collect(),
            rooms: BTreeMap::new(),
        }
    }

    pub fn insert(
        &mut self,
        world: &NativeWorld,
        room: &str,
        id: &str,
        canonical: bool,
        change: PlacementOverride,
    ) -> Result<(), WorldError> {
        if self.world != world.id {
            return Err(invalid("placement projection world changed"));
        }
        if !self.known_rooms.contains(room) {
            return Err(invalid(format!("unknown space {room:?}")));
        }
        let body = change.clone().into_bytes(&self.world, room, id)?;
        let mut stamp = blake3::Hasher::new_derive_key("mundus.placement-key-projection/v1");
        stamp.update(&[u8::from(canonical)]);
        stamp.update(&body);
        let revisions = self.rooms.entry(room.to_owned()).or_default();
        let std::collections::btree_map::Entry::Vacant(slot) = revisions.entry(id.to_owned())
        else {
            return Err(invalid(format!(
                "duplicate projected placement address {room}/{id}"
            )));
        };
        slot.insert(ProjectedOverride {
            stamp: Stamp {
                len: body.len() as u64,
                digest: *stamp.finalize().as_bytes(),
            },
            canonical,
            change,
        });
        Ok(())
    }

    pub fn spaces(&self) -> impl Iterator<Item = &str> {
        self.rooms.keys().map(String::as_str)
    }

    pub(super) fn room(
        &self,
        world: &str,
        room: &str,
    ) -> Result<Option<&ProjectedRoom>, WorldError> {
        if world != self.world {
            return Err(invalid(
                "placement projection does not match the page world",
            ));
        }
        Ok(self.rooms.get(room))
    }
}

impl ProjectedOverride {
    pub fn check_canonical(&self, room: &str, id: &str, found: bool) -> Result<(), WorldError> {
        if self.canonical != found {
            let reason = if self.canonical {
                "declared canonical anchor is absent"
            } else {
                "generated placement address collides with an authored row"
            };
            return Err(invalid(format!(
                "projected placement {room}/{id}: {reason}"
            )));
        }
        Ok(())
    }

    pub fn check_row(
        &self,
        world: &NativeWorld,
        space: &Space,
        geometry: &GeometryLookup,
    ) -> Result<(), WorldError> {
        if let Some(row) = self.change.row() {
            row.check_pose(
                row.pose,
                space,
                |id| geometry.base(world, id),
                |id| geometry.mesh(world, id),
            )?;
        }
        Ok(())
    }
}
