use std::collections::{BTreeSet, hash_map::Entry};

use super::{
    Arc, LoadResult, LoadedRoom, MeshStream, SceneIndex, Stream, SurfaceTable, TextureStream,
};
use bevy::log::info;
use mundus_world::Placement;

/// A full room has no authored page index to answer a surface dependency
/// query. Keep only the distinct base slots from its worker output.
#[derive(Default)]
pub(super) struct DirectSurfaceBases(Option<Box<[usize]>>);

impl DirectSurfaceBases {
    pub(super) fn collect(records: &[Placement], slots: &crate::ModelSlots) -> Self {
        let bases: BTreeSet<_> = records
            .iter()
            .map(|record| slots.bases[&record.base])
            .collect();
        Self(Some(bases.into_iter().collect()))
    }

    fn affected(&self, changed: &BTreeSet<usize>) -> bool {
        !changed.is_empty()
            && self
                .0
                .as_ref()
                .is_none_or(|bases| changed.iter().any(|base| bases.binary_search(base).is_ok()))
    }
}

impl LoadResult {
    pub(super) fn invalidated_surfaces(&self, changed: &BTreeSet<usize>) -> bool {
        if changed.is_empty() {
            return false;
        }
        match &self.result {
            Ok(LoadedRoom::Admission(room, _)) => match &room.page_source {
                Some(pages) => !self.track_record_surfaces || pages.uses_record_surfaces(changed),
                None => self.direct_surface_bases.affected(changed),
            },
            Ok(LoadedRoom::Refresh(_)) => self.direct_surface_bases.affected(changed),
            // A failed job cannot prove its independence. Retry with current inputs.
            Err(_) => true,
        }
    }
}

/// Publish validated material inputs. Page requests produce ordinary replacement
/// draws only for dependent pages. Geometry, texture and render retirement stay
/// with the same owners used for streaming and eviction.
pub(crate) fn apply_record_surfaces(
    index: &mut SceneIndex,
    stream: &mut Stream,
    textures: &mut TextureStream,
    geometry: &mut MeshStream,
    surfaces: Arc<SurfaceTable>,
) {
    let changed = index.4.changed_base_slots(&surfaces, &index.3.header);
    for (slot, version) in surfaces.preview_texture_versions() {
        let revision = match stream.placement_assets.texture_versions.entry(slot) {
            Entry::Occupied(entry) if entry.get().0 == version => continue,
            Entry::Occupied(entry) => entry.get().1 + 1,
            // The slot may already have an inline-world consumer whose
            // backing was acquired before Records first referenced it.
            Entry::Vacant(_) => 1,
        };
        stream
            .placement_assets
            .texture_versions
            .insert(slot, (version, revision));
        textures.invalidate_source(slot);
    }
    if changed.is_empty() {
        index.4 = surfaces;
        return;
    }

    let mut next = SceneIndex::with_surfaces(Arc::clone(&index.3.header), surfaces);
    next.3.spatial = index.3.spatial.clone();
    // Former profile IDs belong to the previous scene. The shared index is
    // keyed by the actual recipe and can still serve those active draws.
    stream
        .placement_assets
        .materials
        .retain(|_, handle| handle.strong_count() > 0);
    stream
        .placement_assets
        .lod_material_profiles
        .retain(|_, profile| profile.strong_count() > 0);
    stream.revision += 1;
    let revision = stream.revision;
    if let Some(load) = &mut stream.inflight {
        load.changed_surface_bases.extend(changed.iter().copied());
    }
    let mut dependent_pages = 0;
    let mut direct_rooms = 0;
    for (name, room) in &mut stream.resident {
        if let Some(pages) = &mut room.pages {
            dependent_pages += pages.change_record_surfaces(
                &changed,
                &index.2,
                revision,
                &stream.page_work,
                room.root,
            );
        } else if room.direct_surface_bases.affected(&changed) {
            // An affected non-paged room uses the normal whole-room refresh.
            stream.rebuild_record_rooms.insert(name.clone());
            stream.failed.remove(name);
            room.requested_revision = revision;
            direct_rooms += 1;
        }
    }
    textures.set_lod_materials(&next);
    geometry.set_surface_index(Arc::clone(&next.0));
    *index = next;
    info!(
        revision,
        changed_bases = changed.len(),
        dependent_pages,
        direct_rooms,
        "record material preview requested"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_surface_dependencies_distinguish_disjoint_exact_and_unknown() {
        let unrelated = DirectSurfaceBases(Some(Box::new([2, 5])));
        let affected = DirectSurfaceBases(Some(Box::new([1, 5])));
        let empty = DirectSurfaceBases(Some(Box::new([])));
        let changed = BTreeSet::from([1, 9]);
        assert!(!unrelated.affected(&changed));
        assert!(affected.affected(&changed));
        assert!(!empty.affected(&changed));
        assert!(DirectSurfaceBases::default().affected(&changed));
        assert!(!DirectSurfaceBases::default().affected(&BTreeSet::new()));
    }
}
