use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;

use crate::placement_pages;
use crate::{
    NativeWorld, PackedPlacementStartup, Space, SpaceScene, TerrainLayout, TerrainLod,
    USER_LAYER_KEY, WORLD_FORMAT_VERSION, WORLD_INDEX_KEY, WorldError, WorldIndex,
    WorldRepresentation, encode, resource_io, resource_validation,
};
use crate::{native_world::GeometryLookup, records_native::NativeCatalog};

use super::{decode_scene, empty_catalog, read_header};

/// Emit checked scenes, terrain pages and overview tiles, stage declared payloads,
/// and emit the index last.
///
/// Stage writes and publish them after this function returns success. Source read
/// errors are fatal except for an absent optional user layer. The payload staging
/// callback must stream each complete resource and reject a mismatched length.
pub fn cook_to(
    read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    write: impl FnMut(&str, &[u8]) -> io::Result<()>,
    stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
) -> Result<(), WorldError> {
    CookOptions::default().cook_to(read, write, stage_payload)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CookOptions {
    /// Emit an independently readable placement page index and pages for each space.
    pub placement_pages: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookProduct {
    Scene,
    TerrainPage { byte_len: u64 },
    TerrainTile { byte_len: u64 },
}

type ProductCache<'a> = dyn FnMut(
        CookProduct,
        [u8; 32],
        &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
    ) -> Result<Vec<u8>, WorldError>
    + 'a;

/// Cook with caller-managed reuse of previously checked products.
///
/// Return the verified product for a content key or invoke its compilation
/// callback on a miss. Continue to stage writes as in [`cook_to`].
pub fn cook_cached_to(
    read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    write: impl FnMut(&str, &[u8]) -> io::Result<()>,
    stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
    cache: impl FnMut(
        CookProduct,
        [u8; 32],
        &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
    ) -> Result<Vec<u8>, WorldError>,
) -> Result<(), WorldError> {
    CookOptions::default().cook_cached_to(read, write, stage_payload, cache)
}

impl CookOptions {
    /// Stage world products as described in [`cook_to`].
    pub fn cook_to(
        self,
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        write: impl FnMut(&str, &[u8]) -> io::Result<()>,
        stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
    ) -> Result<(), WorldError> {
        self.cook_to_with_catalog(read, write, stage_payload, empty_catalog)
    }

    /// Resolve native bases for validation while emitting the original authoring header.
    pub fn cook_to_with_catalog(
        self,
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        write: impl FnMut(&str, &[u8]) -> io::Result<()>,
        stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
        catalog: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeCatalog>, WorldError>,
    ) -> Result<(), WorldError> {
        self.cook_to_with_world(read, write, stage_payload, |index| {
            Ok(Arc::new(NativeWorld::new(index.clone(), catalog(index)?)?))
        })
    }

    /// Validate and build products from the effective world while publishing the authored header.
    pub fn cook_to_with_world(
        self,
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        write: impl FnMut(&str, &[u8]) -> io::Result<()>,
        stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
        project: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeWorld>, WorldError>,
    ) -> Result<(), WorldError> {
        cook(read, write, stage_payload, None, self, project)
    }

    /// Stage world products while reusing verified cache entries as in [`cook_cached_to`].
    pub fn cook_cached_to(
        self,
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        write: impl FnMut(&str, &[u8]) -> io::Result<()>,
        stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
        cache: impl FnMut(
            CookProduct,
            [u8; 32],
            &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
        ) -> Result<Vec<u8>, WorldError>,
    ) -> Result<(), WorldError> {
        self.cook_cached_to_with_catalog(read, write, stage_payload, cache, empty_catalog)
    }

    /// Resolve native geometry before reading scenes and building cached world products.
    pub fn cook_cached_to_with_catalog(
        self,
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        write: impl FnMut(&str, &[u8]) -> io::Result<()>,
        stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
        cache: impl FnMut(
            CookProduct,
            [u8; 32],
            &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
        ) -> Result<Vec<u8>, WorldError>,
        catalog: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeCatalog>, WorldError>,
    ) -> Result<(), WorldError> {
        self.cook_cached_to_with_world(read, write, stage_payload, cache, |index| {
            Ok(Arc::new(NativeWorld::new(index.clone(), catalog(index)?)?))
        })
    }

    /// Reuse existing derived products for the caller's effective world projection.
    pub fn cook_cached_to_with_world(
        self,
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
        write: impl FnMut(&str, &[u8]) -> io::Result<()>,
        stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
        mut cache: impl FnMut(
            CookProduct,
            [u8; 32],
            &mut dyn FnMut() -> Result<Vec<u8>, WorldError>,
        ) -> Result<Vec<u8>, WorldError>,
        project: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeWorld>, WorldError>,
    ) -> Result<(), WorldError> {
        cook(read, write, stage_payload, Some(&mut cache), self, project)
    }
}

fn cook(
    mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    mut write: impl FnMut(&str, &[u8]) -> io::Result<()>,
    mut stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
    mut cache: Option<&mut ProductCache<'_>>,
    options: CookOptions,
    project: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeWorld>, WorldError>,
) -> Result<(), WorldError> {
    let (mut index, mut edits) = read_header(&mut read)?;
    edits
        .apply_portals(&mut index)
        .map_err(|error| resource_validation(USER_LAYER_KEY, error))?;
    let index = Arc::new(index);
    let effective = project(&index)?;
    let placement_pages = options.placement_pages || !index.record_bases.is_empty();
    if let Some((_, categories)) = crate::LodCategories::read_record(&effective, &mut read)? {
        let key = crate::LodCategories::key(&index.id);
        write(&key, &categories).map_err(|error| resource_io(&key, error))?;
    }
    if placement_pages {
        placement_pages::check_namespace(&index)
            .map_err(|error| resource_validation(WORLD_INDEX_KEY, error))?;
        let key = PackedPlacementStartup::KEY;
        match read(key) {
            Ok(bytes) => {
                PackedPlacementStartup::from_bytes(&bytes)?;
                write(key, &bytes).map_err(|error| resource_io(key, error))?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(resource_io(key, error)),
        }
    }
    let geometry = effective.geometry_lookup();
    let mut base_hashes = HashMap::new();
    for space in &index.spaces {
        if let Some(lights) = crate::LocalLights::read(space, &mut read)? {
            let key = crate::LocalLights::key(&space.id);
            let bytes = encode(&lights).map_err(|error| resource_validation(&key, error))?;
            write(&key, &bytes).map_err(|error| resource_io(&key, error))?;
        }
        let key = &space.scene;
        let source = read(key).map_err(|error| resource_io(key, error))?;
        let scene_edits = edits.take_scene(&space.id);
        let (mut scene, _) = decode_scene(&source, space, &scene_edits, &effective, &geometry)?;
        drop(source);
        let terrain = scene.terrain.take();
        scene.terrain_pages = terrain.as_ref().map(TerrainLayout::from);

        let mut compile = || encode(&scene).map_err(|error| resource_validation(key, error));
        let product = if let Some(cache) = cache.as_deref_mut() {
            let hash = scene_product_key(&scene, space, &effective, &geometry, &mut base_hashes)?;
            cache(CookProduct::Scene, hash, &mut compile)?
        } else {
            compile()?
        };
        write(key, &product).map_err(|error| resource_io(key, error))?;
        drop(product);

        if let (Some(terrain), Some(layout)) = (&terrain, &scene.terrain_pages) {
            for coord in layout.pages() {
                for lod in [TerrainLod::Coarse, TerrainLod::Fine] {
                    let key = TerrainLayout::key(&space.id, coord, lod);
                    let mut compile = || {
                        layout
                            .build_page(terrain, coord, lod)
                            .map(|page| page.encode())
                    };
                    let bytes = if let Some(cache) = cache.as_deref_mut() {
                        let byte_len = layout
                            .byte_len(coord, lod)
                            .expect("coordinate comes from layout");
                        let hash = layout
                            .source_hash(terrain, coord, lod)
                            .map_err(|error| resource_validation(&key, error))?;
                        cache(CookProduct::TerrainPage { byte_len }, hash, &mut compile)
                    } else {
                        compile()
                    }
                    .map_err(|error| resource_validation(&key, error))?;
                    write(&key, &bytes).map_err(|error| resource_io(&key, error))?;
                }
            }
            for tile in layout.overview_tiles() {
                let key = TerrainLayout::tile_key(&space.id, tile);
                let mut compile = || {
                    layout
                        .build_tile(terrain, tile, 0)
                        .map(|tile| tile.encode())
                };
                let bytes = if let Some(cache) = cache.as_deref_mut() {
                    let hash = layout
                        .tile_source_hash(terrain, tile)
                        .map_err(|error| resource_validation(&key, error))?;
                    let byte_len = layout
                        .tile_byte_len(tile)
                        .expect("tile layout was checked by the source hash");
                    cache(CookProduct::TerrainTile { byte_len }, hash, &mut compile)
                } else {
                    compile()
                }
                .map_err(|error| resource_validation(&key, error))?;
                write(&key, &bytes).map_err(|error| resource_io(&key, error))?;
            }
        }
        if placement_pages {
            placement_pages::write_pages(scene, &effective, space, &geometry, &mut write)?;
        }
    }
    for texture in &index.textures {
        let layout = texture.layout().expect("validated texture layout");
        stage_payload(&texture.key, layout.byte_len())
            .map_err(|error| resource_io(&texture.key, error))?;
    }
    for mesh in &index.meshes {
        let len = mesh.byte_len().expect("validated mesh layout");
        stage_payload(&mesh.key, len).map_err(|error| resource_io(&mesh.key, error))?;
    }
    let key = WORLD_INDEX_KEY;
    drop(effective);
    let mut index = Arc::unwrap_or_clone(index);
    index.representation = WorldRepresentation::Cooked;
    let bytes = encode(&index).map_err(|error| resource_validation(key, error))?;
    write(key, &bytes).map_err(|error| resource_io(key, error))
}

fn scene_product_key(
    scene: &SpaceScene,
    space: &Space,
    index: &NativeWorld,
    geometry: &GeometryLookup,
    base_hashes: &mut HashMap<String, [u8; 32]>,
) -> Result<[u8; 32], WorldError> {
    // Increment when scene validation or conversion changes independently of the record version.
    const SCENE_PRODUCT_REVISION: u32 = 3;
    let mut hash = blake3::Hasher::new();
    hash.update(b"mundus-world:scene-product\0");
    hash.update(&SCENE_PRODUCT_REVISION.to_le_bytes());
    hash.update(&WORLD_FORMAT_VERSION.to_le_bytes());
    serde_json::to_writer(&mut hash, &(space, scene)).map_err(|source| WorldError::Json {
        record: "scene product inputs",
        source,
    })?;

    let mut seen = HashSet::new();
    for placement in &scene.placements {
        let id = &placement.base;
        if !seen.insert(id) {
            continue;
        }
        let base_hash = if let Some(cached) = base_hashes.get(id) {
            *cached
        } else {
            let base_hash = placement_pages::placement_geometry(index, geometry, id)?;
            base_hashes.insert(id.clone(), base_hash);
            base_hash
        };
        hash.update(&base_hash);
    }
    Ok(*hash.finalize().as_bytes())
}
