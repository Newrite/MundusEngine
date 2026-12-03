use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use mundus_records::{Lookup, Registry, storage::RecordStore};
use mundus_vfs::Vfs;
use mundus_world::{
    WorldIndex,
    records_native::{
        BASE_OBJECT_SCHEMA, MATERIAL_SCHEMA, Material, ObjectDefinition, SurfaceTable,
        TEXTURE_SCHEMA, TextureExport, mesh_version, texture_version,
    },
};

const KEY: &str = "derived/records/native-surfaces-v3.bin";
const MAGIC: [u8; 4] = *b"MSF3";
const HEADER_BYTES: usize = MAGIC.len() + 3 * 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SurfaceCacheStatus {
    Shipped,
    Private,
    Built,
}

pub struct PreparedSurfaces {
    pub table: SurfaceTable,
    pub status: SurfaceCacheStatus,
    pub texture_count: usize,
    body: Vec<u8>,
}

impl PreparedSurfaces {
    pub fn stage(&self, output: &Path) -> io::Result<()> {
        crate::staged_file(output, KEY)?.write_all(&self.body)
    }

    pub fn product_bytes(&self) -> usize {
        self.body.len()
    }

    /// Recheck the staged payloads and native layout before shipping a receipt
    /// prepared against the source. Room and placement changes are independent.
    pub fn matches(
        &self,
        assets: &Vfs,
        world: &WorldIndex,
        store: &RecordStore,
        _registry: &Registry,
    ) -> io::Result<bool> {
        if self.body[4..36] != input_proof(world, store)? {
            return Ok(false);
        }
        Ok(asset_inputs_current(assets, world, &self.table)?
            && self.body[36..68] == asset_proof(world, &self.table)?)
    }
}

/// Open an authenticated native product or build it before the world is admitted.
/// The returned table belongs to the caller's canonical world and record snapshot.
pub fn prepare_surfaces(
    assets: &Vfs,
    world: &WorldIndex,
    store: &RecordStore,
    registry: &Registry,
    cache: Option<&Path>,
) -> io::Result<PreparedSurfaces> {
    let input = input_proof(world, store)?;
    if let Some(bytes) = optional(assets.read(KEY))?
        && let Some(prepared) =
            open_product(bytes, input, assets, world, SurfaceCacheStatus::Shipped)?
    {
        return Ok(prepared);
    }
    let cache_file = cache.map(|path| path.join(blake3::Hash::from_bytes(input).to_hex().as_str()));
    if let Some(path) = &cache_file
        && let Some(bytes) = optional(fs::read(path))?
        && let Some(prepared) =
            open_product(bytes, input, assets, world, SurfaceCacheStatus::Private)?
    {
        return Ok(prepared);
    }
    let table = SurfaceTable::build(world, store, registry, assets, None).map_err(invalid)?;
    let prepared = build_product(world, table, input)?;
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

/// Prepare the Editor's next snapshot using the same recipe owner as its
/// current view. An earlier recipe may still be live when a user undoes an edit.
pub fn prepare_surface_preview(
    assets: &Vfs,
    world: &WorldIndex,
    store: &RecordStore,
    registry: &Registry,
    previous: &SurfaceTable,
) -> io::Result<SurfaceTable> {
    SurfaceTable::build(world, store, registry, assets, Some(previous)).map_err(invalid)
}

fn build_product(
    world: &WorldIndex,
    table: SurfaceTable,
    input: [u8; 32],
) -> io::Result<PreparedSurfaces> {
    let assets = asset_proof(world, &table)?;
    let texture_count = table.dependent_texture_slots().count();
    let payload = table.encode().map_err(invalid)?;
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
    Ok(PreparedSurfaces {
        table,
        status: SurfaceCacheStatus::Built,
        texture_count,
        body,
    })
}

fn input_proof(world: &WorldIndex, store: &RecordStore) -> io::Result<[u8; 32]> {
    let registry = store.registry();
    let mut hash = blake3::Hasher::new_derive_key("mundus.records/native-surfaces/v3");
    serde_json::to_writer(
        &mut hash,
        &(
            &world.id,
            &world.base_objects,
            &world.record_bases,
            &world.meshes,
            &world.textures,
        ),
    )
    .map_err(io::Error::other)?;
    let snapshot = store.snapshot();
    let mut visited = BTreeSet::new();
    let mut pending = Vec::with_capacity(world.record_bases.len());
    for binding in &world.record_bases {
        let context = || format!("{} base {} ({})", world.id, binding.id, binding.definition);
        let winner = match snapshot.outcome(&binding.definition) {
            Lookup::Found(winner) => winner,
            Lookup::Removed(winner) => {
                return Err(invalid(format!(
                    "{}: ObjectDefinition removed by {}",
                    context(),
                    winner.source
                )));
            }
            Lookup::Missing => {
                return Err(invalid(format!(
                    "{}: ObjectDefinition is missing",
                    context()
                )));
            }
        };
        if winner.schema.as_str() != BASE_OBJECT_SCHEMA {
            return Err(invalid(format!(
                "{} from {} has type {}, expected {BASE_OBJECT_SCHEMA}",
                context(),
                winner.source,
                winner.schema
            )));
        }
        pending.push(winner.key);
    }
    while let Some(key) = pending.pop() {
        if visited.insert(key)
            && let Lookup::Found(winner) = snapshot.outcome_packed(key)
        {
            pending.extend(winner.references.iter().map(|edge| edge.target));
        }
    }
    // Order proof rows by stable identity. Packed package slots are local to a
    // snapshot and may change when an otherwise unrelated mod enters a profile.
    let mut consumed = visited
        .into_iter()
        .map(|key| {
            let record = snapshot
                .key(key)
                .ok_or_else(|| invalid("invalid native record key"))?;
            let Lookup::Found(winner) = snapshot.outcome_packed(key) else {
                return Err(invalid(format!("native dependency {record} is missing")));
            };
            Ok((record, winner))
        })
        .collect::<io::Result<Vec<_>>>()?;
    consumed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (key, winner) in consumed {
        let schema = match winner.schema.as_str() {
            BASE_OBJECT_SCHEMA => registry.require_binding::<ObjectDefinition>(),
            MATERIAL_SCHEMA => registry.require_binding::<Material>(),
            TEXTURE_SCHEMA => registry.require_binding::<TextureExport>(),
            id => registry
                .require(id, winner.version)
                .map(|(_, schema)| schema),
        }
        .map_err(|error| invalid(error.to_string()))?;
        let body = store.body_fingerprint(winner).map_err(io::Error::other)?;
        serde_json::to_writer(&mut hash, &(key, body.len)).map_err(io::Error::other)?;
        hash.update(&schema.fingerprint());
        hash.update(&body.digest);
    }
    Ok(*hash.finalize().as_bytes())
}

fn asset_inputs_current(
    assets: &Vfs,
    world: &WorldIndex,
    table: &SurfaceTable,
) -> io::Result<bool> {
    for (slot, expected) in table.texture_versions() {
        if texture_version(world, assets, slot).map_err(invalid)? != expected {
            return Ok(false);
        }
    }
    for (slot, expected) in table.mesh_versions() {
        if mesh_version(world, assets, slot).map_err(invalid)? != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

fn asset_proof(world: &WorldIndex, table: &SurfaceTable) -> io::Result<[u8; 32]> {
    let mut hash = blake3::Hasher::new_derive_key("mundus.records/native-surface-assets/v3");
    for (slot, version) in table.texture_versions() {
        let texture = &world.textures[slot];
        serde_json::to_writer(&mut hash, &("texture", &texture.key, version.len))
            .map_err(io::Error::other)?;
        hash.update(&version.digest);
    }
    for (slot, version) in table.mesh_versions() {
        let mesh = &world.meshes[slot];
        serde_json::to_writer(&mut hash, &("mesh", &mesh.key, version.len))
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
    status: SurfaceCacheStatus,
) -> io::Result<Option<PreparedSurfaces>> {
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
    let Ok(table) = SurfaceTable::decode(body, world) else {
        return Ok(None);
    };
    // Revalidate a failed cached dependency from its winning record so the
    // diagnostic identifies the object, provider and offending asset.
    if head[36..68] != asset_proof(world, &table)?
        || !asset_inputs_current(assets, world, &table).unwrap_or(false)
    {
        return Ok(None);
    }
    let texture_count = table.dependent_texture_slots().count();
    Ok(Some(PreparedSurfaces {
        table,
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
