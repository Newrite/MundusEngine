//! Shared authored Records for tests that build worlds from the Portal Lab fixture.
use super::{SurfaceTable, WorldIndex, editor, launch};
use mundus_vfs::{Mount, Vfs};
use std::{path::Path, sync::Arc};

pub(super) fn portal_surfaces(header: &WorldIndex) -> Arc<SurfaceTable> {
    if header.record_bases.is_empty() {
        return Arc::default();
    }
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let assets = Vfs::new(vec![Mount::loose(&source).unwrap()]);
    let registry = mundus_game::registry().unwrap();
    let store = mundus_records::storage::RecordStore::open_for_cooking(&assets, &registry)
        .unwrap()
        .unwrap();
    Arc::new(SurfaceTable::build(header, &store, &registry, &assets, None).unwrap())
}

pub(super) fn open_editor(
    sources: &[launch::Source],
    directory: &Path,
) -> (Arc<Vfs>, editor::Editor) {
    let (vfs, _) = launch::open_inputs(sources).unwrap();
    let editor = launch::open_world_editor(sources, directory, &vfs, |header| {
        Ok(portal_surfaces(header).project_world(header))
    })
    .unwrap();
    (vfs, editor)
}

/// Native DTO for tests that edit geometry or render bindings directly.
pub(super) fn inline_portal_world(header: WorldIndex) -> WorldIndex {
    let header = Arc::new(header);
    Arc::unwrap_or_clone(portal_surfaces(&header).project_world(&header))
}
