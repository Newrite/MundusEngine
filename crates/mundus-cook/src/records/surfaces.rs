use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use mundus_records::{Lookup, Operation, Registry, Winner, storage::RecordStore};
use mundus_vfs::Vfs;
use mundus_world::{
    WorldIndex,
    records_native::{BASE_OBJECT_SCHEMA, SurfaceTable},
};

const KEY: &str = "derived/records/native-surfaces-v1.bin";
const MAGIC: [u8; 4] = *b"MSF1";
const HEADER_BYTES: usize = MAGIC.len() + 3 * 32;

struct InputProof<'a> {
    digest: [u8; 32],
    required: Vec<&'a Winner>,
}

impl InputProof<'_> {
    fn verify_bodies(&self, store: &RecordStore) -> io::Result<()> {
        for winner in &self.required {
            store.verify_winner(winner).map_err(io::Error::other)?;
        }
        Ok(())
    }
}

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
        registry: &Registry,
    ) -> io::Result<bool> {
        if self.body[4..36] != input_proof(world, store, registry)?.digest {
            return Ok(false);
        }
        let (textures, _) = texture_proof(assets, world, &self.table)?;
        Ok(self.body[36..68] == textures)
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
    let input = input_proof(world, store, registry)?;
    if let Some(bytes) = optional(assets.read(KEY))?
        && let Some(prepared) = open_product(
            bytes,
            input.digest,
            assets,
            world,
            SurfaceCacheStatus::Shipped,
        )?
    {
        input.verify_bodies(store)?;
        return Ok(prepared);
    }
    let cache_file =
        cache.map(|path| path.join(blake3::Hash::from_bytes(input.digest).to_hex().as_str()));
    if let Some(path) = &cache_file
        && let Some(bytes) = optional(fs::read(path))?
        && let Some(prepared) = open_product(
            bytes,
            input.digest,
            assets,
            world,
            SurfaceCacheStatus::Private,
        )?
    {
        input.verify_bodies(store)?;
        return Ok(prepared);
    }
    let table = SurfaceTable::build(world, store, registry).map_err(invalid)?;
    let (textures, texture_count) = texture_proof(assets, world, &table)?;
    let payload = table.encode().map_err(invalid)?;
    let mut body = Vec::with_capacity(HEADER_BYTES + payload.len());
    body.extend(MAGIC);
    body.extend(input.digest);
    body.extend(textures);
    let digest = blake3::Hasher::new()
        .update(&body)
        .update(&payload)
        .finalize();
    body.extend(digest.as_bytes());
    body.extend(payload);
    if let Some(path) = cache_file {
        let parent = path.parent().expect("cache file has a parent");
        fs::create_dir_all(parent)?;
        let mut staging = tempfile::NamedTempFile::new_in(parent)?;
        staging.write_all(&body)?;
        staging.as_file().sync_all()?;
        staging.persist(path).map_err(|error| error.error)?;
    }
    Ok(PreparedSurfaces {
        table,
        status: SurfaceCacheStatus::Built,
        texture_count,
        body,
    })
}

fn input_proof<'a>(
    world: &WorldIndex,
    store: &'a RecordStore,
    registry: &Registry,
) -> io::Result<InputProof<'a>> {
    let mut hash = blake3::Hasher::new_derive_key("mundus.records/native-surfaces/v1");
    serde_json::to_writer(
        &mut hash,
        &(
            &world.id,
            &world.base_objects,
            &world.meshes,
            &world.textures,
        ),
    )
    .map_err(io::Error::other)?;
    let snapshot = store.snapshot();
    let mut visited = BTreeSet::new();
    let mut pending: Vec<_> = snapshot
        .entries()
        .filter(|winner| {
            winner.schema.as_str() == BASE_OBJECT_SCHEMA && winner.op == Operation::Put
        })
        .map(|winner| winner.key)
        .collect();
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
    for (key, winner) in &consumed {
        let schema = registry
            .get(winner.schema.as_str())
            .ok_or_else(|| invalid(format!("missing native schema {}", winner.schema)))?;
        let body = store.body_fingerprint(winner).map_err(io::Error::other)?;
        serde_json::to_writer(&mut hash, &(key, body.len)).map_err(io::Error::other)?;
        hash.update(&schema.fingerprint());
        hash.update(&body.digest);
    }
    Ok(InputProof {
        digest: *hash.finalize().as_bytes(),
        required: consumed.into_iter().map(|(_, winner)| winner).collect(),
    })
}

fn texture_proof(
    assets: &Vfs,
    world: &WorldIndex,
    table: &SurfaceTable,
) -> io::Result<([u8; 32], usize)> {
    let mut hash = blake3::Hasher::new_derive_key("mundus.records/native-surface-textures/v1");
    let mut count = 0;
    for slot in table.dependent_texture_slots(world) {
        let texture = &world.textures[slot];
        let len = texture.layout().expect("checked texture layout").byte_len();
        let fingerprint = assets.resource_fingerprint(&texture.key, len)?.fingerprint;
        if fingerprint.len != len {
            return Err(invalid(format!(
                "{} has incorrect texture payload length",
                texture.key
            )));
        }
        serde_json::to_writer(&mut hash, &(&texture.key, len)).map_err(io::Error::other)?;
        hash.update(&fingerprint.digest);
        count += 1;
    }
    Ok((*hash.finalize().as_bytes(), count))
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
    let (textures, texture_count) = texture_proof(assets, world, &table)?;
    if head[36..68] != textures {
        return Ok(None);
    }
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
