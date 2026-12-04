//! Shared authored Records for tests that build worlds from the Portal Lab fixture.
use super::{NativeWorld, WorldIndex, editor, launch};
use mundus_records::{
    authoring,
    storage::{AUTHORING_KEY, PackageDocument, RecordStore},
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::records_native::NativeCatalog;
use std::{fs, path::Path, sync::Arc};

fn portal_assets() -> Vfs {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    Vfs::new(vec![Mount::loose(&source).unwrap()])
}

pub(super) fn portal_document() -> PackageDocument {
    authoring::parse(include_str!("../../../data/portal-lab/records/package.kdl")).unwrap()
}

fn checked(assets: &Vfs, header: Arc<WorldIndex>, store: Option<RecordStore>) -> Arc<NativeWorld> {
    let catalog = match store {
        Some(store) => NativeCatalog::build(&header, &store, assets, None).unwrap(),
        None => NativeCatalog::default(),
    };
    Arc::new(NativeWorld::new(header, Arc::new(catalog)).unwrap())
}

pub(super) fn world(assets: &Vfs, header: Arc<WorldIndex>) -> Arc<NativeWorld> {
    let registry = mundus_game::registry().unwrap();
    let store = RecordStore::open_for_cooking(assets, &registry).unwrap();
    checked(assets, header, store)
}

pub(super) fn portal_world(header: Arc<WorldIndex>) -> Arc<NativeWorld> {
    world(&portal_assets(), header)
}

pub(super) fn from_document(
    assets: &Vfs,
    header: Arc<WorldIndex>,
    document: &PackageDocument,
) -> Arc<NativeWorld> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(AUTHORING_KEY);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, authoring::render(document)).unwrap();
    let records = Vfs::new(vec![Mount::loose(dir.path()).unwrap()]);
    let store = RecordStore::open_for_cooking(&records, &mundus_game::registry().unwrap()).unwrap();
    checked(assets, header, store)
}

pub(super) fn open_editor(
    sources: &[launch::Source],
    directory: &Path,
) -> (Arc<Vfs>, editor::Editor) {
    let (vfs, _) = launch::open_inputs(sources).unwrap();
    let source = launch::world_editor_source(sources).unwrap();
    launch::validate_world_editor_baseline(source, directory, &vfs).unwrap();
    let editor = launch::open_world_editor(directory, &vfs, |header| {
        let native = if mundus_records::storage::advertised(&vfs).unwrap() {
            world(&vfs, header.clone())
        } else {
            portal_world(header.clone())
        };
        Ok(native.catalog().clone())
    })
    .unwrap();
    (vfs, editor)
}
