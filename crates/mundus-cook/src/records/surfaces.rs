use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use mundus_records::storage::RecordStore;
use mundus_vfs::Vfs;
use mundus_world::{
    WorldIndex,
    records_native::{
        CatalogInputs, NativeCatalog, ResourceBindings, TextureVersion, mesh_version,
        texture_version,
    },
};

const KEY: &str = "derived/records/native-catalog-v8.bin";
const MAGIC: [u8; 4] = *b"MSF8";
const HEADER_BYTES: usize = MAGIC.len() + 3 * 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogCacheStatus {
    Shipped,
    Private,
    Built,
}

pub struct PreparedCatalog {
    pub catalog: Arc<NativeCatalog>,
    pub status: CatalogCacheStatus,
    pub texture_count: usize,
    body: Vec<u8>,
}

impl PreparedCatalog {
    pub fn stage(&self, output: &Path) -> io::Result<()> {
        crate::staged_file(output, KEY)?.write_all(&self.body)
    }

    pub fn product_bytes(&self) -> usize {
        self.body.len()
    }

    /// Recheck the staged payloads and native inputs prior to publication.
    pub fn matches(
        &self,
        assets: &Vfs,
        world: &WorldIndex,
        store: &RecordStore,
    ) -> io::Result<bool> {
        self.matches_with_resources(assets, world, store, &ResourceBindings::default())
    }

    pub fn matches_with_resources(
        &self,
        assets: &Vfs,
        world: &WorldIndex,
        store: &RecordStore,
        resources: &ResourceBindings,
    ) -> io::Result<bool> {
        let inputs =
            CatalogInputs::resolve_with_resources(world, store, resources).map_err(invalid)?;
        if self.body[4..36] != inputs.fingerprint().map_err(invalid)? {
            return Ok(false);
        }
        Ok(asset_inputs_current(
            assets,
            world,
            &self.catalog,
            self.catalog.texture_versions(),
        )? && self.body[36..68] == asset_proof(world, &self.catalog, &inputs)?)
    }
}

/// Open a checked native product or build it before any rooms are admitted.
pub fn prepare_catalog(
    assets: &Vfs,
    world: &WorldIndex,
    store: &RecordStore,
    cache: Option<&Path>,
) -> io::Result<PreparedCatalog> {
    prepare_catalog_with_resources(assets, world, store, cache, &ResourceBindings::default())
}

pub fn prepare_catalog_with_resources(
    assets: &Vfs,
    world: &WorldIndex,
    store: &RecordStore,
    cache: Option<&Path>,
    resources: &ResourceBindings,
) -> io::Result<PreparedCatalog> {
    let inputs = CatalogInputs::resolve_with_resources(world, store, resources).map_err(invalid)?;
    let input = inputs.fingerprint().map_err(invalid)?;
    if let Some(bytes) = optional(assets.read(KEY))?
        && let Some(prepared) = open_product(
            bytes,
            input,
            assets,
            world,
            &inputs,
            CatalogCacheStatus::Shipped,
        )?
    {
        return Ok(prepared);
    }
    let cache_file = cache.map(|path| path.join(blake3::Hash::from_bytes(input).to_hex().as_str()));
    if let Some(path) = &cache_file
        && let Some(bytes) = optional(fs::read(path))?
        && let Some(prepared) = open_product(
            bytes,
            input,
            assets,
            world,
            &inputs,
            CatalogCacheStatus::Private,
        )?
    {
        return Ok(prepared);
    }
    let catalog = inputs.build(assets, None).map_err(invalid)?;
    let prepared = build_product(world, catalog, &inputs, input)?;
    if let Some(path) = cache_file {
        let parent = path.parent().expect("cache file has a parent");
        fs::create_dir_all(parent)?;
        let mut staging = tempfile::NamedTempFile::new_in(parent)?;
        staging.write_all(&prepared.body)?;
        staging.as_file().sync_all()?;
        staging.persist(path).map_err(|error| error.error)?;
    }
    Ok(prepared)
}

/// Keep recipes alive across an Editor transaction while preparing the candidate catalogue.
pub fn prepare_catalog_preview(
    assets: &Vfs,
    world: &WorldIndex,
    store: &RecordStore,
    previous: &NativeCatalog,
) -> io::Result<NativeCatalog> {
    prepare_catalog_preview_with_resources(
        assets,
        world,
        store,
        previous,
        &ResourceBindings::default(),
    )
}

pub fn prepare_catalog_preview_with_resources(
    assets: &Vfs,
    world: &WorldIndex,
    store: &RecordStore,
    previous: &NativeCatalog,
    resources: &ResourceBindings,
) -> io::Result<NativeCatalog> {
    let terrain_keys = resources
        .terrain_materials
        .iter()
        .chain(previous.terrain_material_keys())
        .cloned();
    CatalogInputs::resolve_with_terrain_keys(world, store, resources, terrain_keys)
        .and_then(|inputs| inputs.build(assets, Some(previous)))
        .map_err(invalid)
}

fn build_product(
    world: &WorldIndex,
    catalog: NativeCatalog,
    inputs: &CatalogInputs<'_>,
    input: [u8; 32],
) -> io::Result<PreparedCatalog> {
    let assets = asset_proof(world, &catalog, inputs)?;
    let texture_count = catalog.texture_versions().count();
    let payload = inputs.encode_product(&catalog).map_err(invalid)?;
    let mut body = Vec::with_capacity(HEADER_BYTES + payload.len());
    body.extend(MAGIC);
    body.extend(input);
    body.extend(assets);
    let digest = blake3::Hasher::new()
        .update(&body)
        .update(&payload)
        .finalize();
    body.extend(digest.as_bytes());
    body.extend(payload);
    Ok(PreparedCatalog {
        catalog: Arc::new(catalog),
        status: CatalogCacheStatus::Built,
        texture_count,
        body,
    })
}

fn asset_inputs_current(
    assets: &Vfs,
    world: &WorldIndex,
    catalog: &NativeCatalog,
    textures: impl Iterator<Item = (usize, TextureVersion)>,
) -> io::Result<bool> {
    for (slot, expected) in textures {
        if texture_version(world, assets, slot).map_err(invalid)? != expected {
            return Ok(false);
        }
    }
    for (slot, expected) in catalog.mesh_versions() {
        if mesh_version(world, assets, slot).map_err(invalid)? != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

fn fixed_textures<'a>(
    catalog: &'a NativeCatalog,
    inputs: &'a CatalogInputs<'_>,
) -> impl Iterator<Item = (usize, TextureVersion)> + 'a {
    catalog
        .texture_versions()
        .filter(|(slot, _)| inputs.is_fixed_texture(*slot))
}

fn asset_proof(
    world: &WorldIndex,
    catalog: &NativeCatalog,
    inputs: &CatalogInputs<'_>,
) -> io::Result<[u8; 32]> {
    // Managed backing is checked from the current VFS on decode. Its selector
    // and layout enter the structural receipt, which survives RGB edits.
    let mut hash = blake3::Hasher::new_derive_key("mundus.records/native-catalog-assets/v7");
    for (slot, version) in fixed_textures(catalog, inputs) {
        serde_json::to_writer(
            &mut hash,
            &("texture", &world.textures[slot].key, version.len),
        )
        .map_err(io::Error::other)?;
        hash.update(&version.digest);
    }
    for (slot, version) in catalog.mesh_versions() {
        serde_json::to_writer(&mut hash, &("mesh", &world.meshes[slot].key, version.len))
            .map_err(io::Error::other)?;
        hash.update(&version.digest);
    }
    Ok(*hash.finalize().as_bytes())
}

fn open_product(
    bytes: Vec<u8>,
    input: [u8; 32],
    assets: &Vfs,
    world: &WorldIndex,
    inputs: &CatalogInputs<'_>,
    status: CatalogCacheStatus,
) -> io::Result<Option<PreparedCatalog>> {
    let Some((head, body)) = bytes.split_at_checked(HEADER_BYTES) else {
        return Ok(None);
    };
    if head[..4] != MAGIC || head[4..36] != input {
        return Ok(None);
    }
    let digest = blake3::Hasher::new()
        .update(&head[..68])
        .update(body)
        .finalize();
    if digest.as_bytes() != &head[68..] {
        return Ok(None);
    }
    let Ok(catalog) = inputs.decode_product(assets, body) else {
        return Ok(None);
    };
    // Diagnose a failed cached dependency from the current winning definition.
    if head[36..68] != asset_proof(world, &catalog, inputs)?
        || !asset_inputs_current(assets, world, &catalog, fixed_textures(&catalog, inputs))
            .unwrap_or(false)
    {
        return Ok(None);
    }
    let texture_count = catalog.texture_versions().count();
    Ok(Some(PreparedCatalog {
        catalog: Arc::new(catalog),
        status,
        texture_count,
        body: bytes,
    }))
}

fn optional(result: io::Result<Vec<u8>>) -> io::Result<Option<Vec<u8>>> {
    match result {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
