//! Persistent derivation of the current terrain page wire from accepted channels.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use mundus_vfs::{DeltaPublication, Mount, ResourceFingerprint, Vfs, publish_private_mirror};
use mundus_world::{NativeWorld, Terrain, TerrainLayout, TerrainProductProof, WorldError};
use serde::{Deserialize, Serialize};

use crate::cache::ProductCache;
use crate::terrain_input::EffectiveTerrain;

pub const INDEX_KEY: &str = "terrain-prepared/index.json";
const VERSION: u32 = 1;

pub struct PreparedTerrain {
    pub vfs: Vfs,
    pub layouts: BTreeMap<String, TerrainLayout>,
    pub pack_path: Option<PathBuf>,
    pub stats: TerrainPreparationStats,
}

#[derive(Debug, Default)]
pub struct TerrainPreparationStats {
    pub geometry_built: usize,
    pub geometry_reused: usize,
    pub paint_built: usize,
    pub paint_reused: usize,
    pub pages_published: usize,
    pub pages_reused: usize,
    pub pages_removed: usize,
    pub payload_bytes_written: u64,
    pub cache_metadata_bytes: u64,
    pub component_payload_bytes_written: u64,
    pub component_metadata_bytes_written: u64,
    pub manifest_bytes_written: u64,
    pub pack_shard_bytes_written: u64,
    pub pack_catalog_bytes_written: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Body {
    len: u64,
    digest: [u8; 32],
}

impl From<ResourceFingerprint> for Body {
    fn from(value: ResourceFingerprint) -> Self {
        Self {
            len: value.len,
            digest: value.digest,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ProductReceipt {
    proof: TerrainProductProof,
    body: Body,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct RoomReceipt {
    source: [u8; 32],
    layout: TerrainLayout,
    blocks: Vec<[[u8; 32]; 2]>,
    products: BTreeMap<String, ProductReceipt>,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    world: String,
    rooms: BTreeMap<String, RoomReceipt>,
}

struct Previous {
    mount: Mount,
    manifest: Manifest,
    marker: ResourceFingerprint,
}

pub fn prepare(
    vfs: &Vfs,
    world: &NativeWorld,
    terrain: &EffectiveTerrain,
    cache: &Path,
) -> Result<PreparedTerrain, WorldError> {
    let fields = terrain.fields.values().filter_map(|field| {
        world
            .space_id(&field.space)
            .map(|room| (room, &field.terrain))
    });
    prepare_fields(vfs, world, fields, cache)
}

/// Prepare the runtime overlay from dense effective fields. The field owner
/// has already resolved and validated authored coverage and layer identities.
fn prepare_fields<'a>(
    vfs: &Vfs,
    world: &NativeWorld,
    fields: impl IntoIterator<Item = (&'a str, &'a Terrain)>,
    cache: &Path,
) -> Result<PreparedTerrain, WorldError> {
    let mut rooms_to_prepare = BTreeMap::new();
    for (room, terrain) in fields {
        let space = world
            .space(room)
            .ok_or_else(|| invalid(format!("prepared Terrain has unknown room {room}")))?;
        terrain.validate()?;
        terrain.check_bounds(space)?;
        if rooms_to_prepare.insert(room, terrain).is_some() {
            return Err(invalid(format!(
                "multiple prepared Terrain fields for room {room}"
            )));
        }
    }
    let fields = rooms_to_prepare;
    let directory = world.graph().map_or_else(
        || cache.join("terrain-prepared"),
        |graph| {
            let key = graph.world_key();
            cache
                .join("TerrainWorlds")
                .join(format!("{}-{:08x}", key.origin(), key.local().get()))
                .join("terrain-prepared")
        },
    );
    let output = directory.join("pack");
    if fields.is_empty()
        && !output
            .join("active.idx")
            .try_exists()
            .map_err(|error| io_error(INDEX_KEY, error))?
    {
        return Ok(PreparedTerrain {
            vfs: vfs.clone(),
            layouts: Default::default(),
            pack_path: None,
            stats: Default::default(),
        });
    }
    let owner = world
        .graph()
        .map_or_else(|| world.id.clone(), |graph| graph.world_key().to_string());
    fs::create_dir_all(&directory).map_err(|error| io_error(INDEX_KEY, error))?;
    let mut stage = None;
    let mut parts = ProductCache::open(directory.join("channels"))
        .map_err(|error| io_error(INDEX_KEY, error))?;
    let mut stats = TerrainPreparationStats::default();
    let mut repair = false;
    let expected_products = fields
        .values()
        .map(|terrain| TerrainLayout::from(*terrain).products().count() as u64)
        .fold(0u64, u64::saturating_add);
    let previous = match previous(&output, &owner, expected_products, &mut stats) {
        Ok(previous) => previous,
        Err(error) if damaged(&error) => {
            repair = true;
            None
        }
        Err(error) => return Err(error),
    };
    let mut rooms = BTreeMap::new();
    let mut changed = Vec::new();
    let mut extents = previous
        .as_ref()
        .and_then(|previous| previous.mount.packed_extents());
    for (room, terrain) in fields {
        let prior = previous
            .as_ref()
            .and_then(|previous| previous.manifest.rooms.get(room));
        let layout = TerrainLayout::from(terrain);
        let (source, blocks) = source_proof(terrain);
        let mut products = BTreeMap::new();
        let source_unchanged =
            prior.is_some_and(|prior| prior.source == source && prior.layout == layout);
        let changed_blocks = prior
            .filter(|prior| prior.layout == layout && prior.blocks.len() == blocks.len())
            .map(|prior| {
                prior
                    .blocks
                    .iter()
                    .zip(&blocks)
                    .map(|(before, after)| [before[0] != after[0], before[1] != after[1]])
                    .collect::<Vec<_>>()
            });
        for product in layout.products() {
            let key = product.key(room);
            let old = prior.and_then(|prior| prior.products.get(&key)).copied();
            let prior_body = match (extents.as_mut(), old) {
                (Some(extents), Some(old)) => extents
                    .fingerprint(&key)
                    .map_err(|error| io_error(&key, error))?
                    .is_some_and(|fingerprint| Body::from(fingerprint) == old.body),
                _ => false,
            };
            if source_unchanged && prior_body {
                stats.geometry_reused += 1;
                stats.paint_reused += 1;
                stats.pages_reused += 1;
                products.insert(key, old.expect("checked prior receipt"));
                continue;
            }
            let plan = layout.plan_product(terrain, product)?;
            let [height_changed, paint_changed] =
                changed_blocks.as_ref().map_or([true; 2], |changed| {
                    [
                        touches_source_change(plan.footprint(), layout.dimensions, changed, 0, 1),
                        touches_source_change(plan.footprint(), layout.dimensions, changed, 1, 0),
                    ]
                });
            let reusable = old.filter(|_| prior_body);
            if let Some(old) = reusable.filter(|_| !height_changed && !paint_changed) {
                stats.geometry_reused += 1;
                stats.paint_reused += 1;
                stats.pages_reused += 1;
                products.insert(key, old);
                continue;
            }
            let proof = plan.proof_reusing(
                reusable
                    .filter(|_| !height_changed)
                    .map(|old| old.proof.geometry),
                reusable
                    .filter(|_| !paint_changed)
                    .map(|old| old.proof.paint),
            )?;
            if prior_body && old.is_some_and(|old| old.proof == proof) {
                stats.geometry_reused += 1;
                stats.paint_reused += 1;
                stats.pages_reused += 1;
                products.insert(key, old.expect("checked prior receipt"));
                continue;
            }
            let bytes = plan.build_cached(proof, &mut parts)?;
            let body = Body::from(ResourceFingerprint::from_bytes(&bytes));
            if prior_body && old.is_some_and(|old| old.body == body) {
                stats.pages_reused += 1;
            } else {
                write(staging(&mut stage, &directory)?, &key, &bytes)?;
                changed.push(key.clone());
                stats.pages_published += 1;
                stats.payload_bytes_written += body.len;
            }
            products.insert(key, ProductReceipt { proof, body });
        }
        rooms.insert(
            room.to_owned(),
            RoomReceipt {
                source,
                layout,
                blocks,
                products,
            },
        );
    }
    stats.geometry_built = parts.terrain_geometry.built;
    stats.geometry_reused += parts.terrain_geometry.reused;
    stats.paint_built = parts.terrain_paint.built;
    stats.paint_reused += parts.terrain_paint.reused;
    stats.component_payload_bytes_written =
        parts.terrain_geometry.payload_bytes_written + parts.terrain_paint.payload_bytes_written;
    stats.component_metadata_bytes_written =
        parts.terrain_geometry.checksum_bytes_written + parts.terrain_paint.checksum_bytes_written;
    let manifest = Manifest {
        version: VERSION,
        world: owner,
        rooms,
    };
    let layouts = manifest
        .rooms
        .iter()
        .map(|(room, entry)| (room.clone(), entry.layout))
        .collect();
    let mount = if previous
        .as_ref()
        .is_none_or(|prior| prior.manifest != manifest)
        || !changed.is_empty()
    {
        let marker = to_bytes(&manifest)?;
        let stage = staging(&mut stage, &directory)?;
        write(stage, INDEX_KEY, &marker)?;
        stats.manifest_bytes_written = marker.len() as u64;
        let stage_pack = Vfs::new(vec![
            Mount::loose(stage).map_err(|error| io_error(INDEX_KEY, error))?,
        ]);
        let changed: Vec<_> = std::iter::once(INDEX_KEY)
            .chain(changed.iter().map(String::as_str))
            .collect();
        let removed = previous
            .as_ref()
            .into_iter()
            .flat_map(|prior| &prior.manifest.rooms)
            .flat_map(|(room, prior)| {
                prior.products.keys().filter(|key| {
                    manifest
                        .rooms
                        .get(room)
                        .is_none_or(|current| !current.products.contains_key(*key))
                })
            })
            .map(String::as_str)
            .collect::<Vec<_>>();
        stats.pages_removed = removed.len();
        if repair {
            let published = publish_private_mirror(&stage_pack, &output)
                .map_err(|error| io_error(INDEX_KEY, error))?;
            stats.pack_shard_bytes_written = published.written_bytes;
            stats.pack_catalog_bytes_written = fs::metadata(output.join("active.idx"))
                .map_err(|error| io_error(INDEX_KEY, error))?
                .len();
        } else {
            // An unchanged logical body can need physical repair after a failed extent check.
            let published = mundus_vfs::repair_private_delta(
                &stage_pack,
                &output,
                DeltaPublication {
                    marker: INDEX_KEY,
                    expected_marker: previous.as_ref().map(|prior| prior.marker),
                    changed: &changed,
                    removed: &removed,
                    aliases: &[],
                    max_written_bytes: u64::MAX,
                },
            )
            .map_err(|error| io_error(INDEX_KEY, error))?;
            stats.pack_shard_bytes_written = published.entries.written_bytes;
            stats.pack_catalog_bytes_written = published.catalog_bytes;
        }
        let mount = Mount::packed(&output).map_err(|error| io_error(INDEX_KEY, error))?;
        let accepted = Vfs::new(vec![mount.clone()]);
        let expected = ResourceFingerprint::from_bytes(&marker);
        if accepted
            .resource_fingerprint(INDEX_KEY, 0)
            .map_err(|error| io_error(INDEX_KEY, error))?
            .fingerprint
            != expected
        {
            return Err(io_error(
                INDEX_KEY,
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "terrain cache generation changed before mounting",
                ),
            ));
        }
        mount
    } else {
        previous.expect("existing checked manifest").mount
    };
    let vfs = vfs
        .with_private_terrain(mount)
        .map_err(|error| io_error(INDEX_KEY, error))?;
    Ok(PreparedTerrain {
        vfs,
        layouts,
        pack_path: Some(output),
        stats,
    })
}

fn previous(
    output: &Path,
    owner: &str,
    expected_products: u64,
    stats: &mut TerrainPreparationStats,
) -> Result<Option<Previous>, WorldError> {
    let mount = match Mount::packed(output) {
        Ok(mount) => mount,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(INDEX_KEY, error)),
    };
    let pack = Vfs::new(vec![mount.clone()]);
    let length = pack
        .resource_len(INDEX_KEY)
        .map_err(|error| io_error(INDEX_KEY, error))?;
    // Product receipts scale with the runtime catalogue, not field dimensions.
    // Also allow prior coverage to be larger on a shrink or removed room.
    let limit = expected_products
        .saturating_mul(2048)
        .saturating_add(64 << 20);
    if length > limit {
        return Err(invalid("terrain receipt exceeds its validated extent"));
    }
    let bytes = pack
        .read_range_exact_measured(INDEX_KEY, 0..length, length)
        .map_err(|error| io_error(INDEX_KEY, error))?
        .bytes;
    stats.cache_metadata_bytes += length;
    let marker = ResourceFingerprint::from_bytes(&bytes);
    let manifest: Manifest =
        serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
    if manifest.version != VERSION {
        return Err(invalid("unsupported terrain receipt version"));
    }
    if manifest.world != owner {
        return Err(io_error(
            INDEX_KEY,
            io::Error::other("terrain cache belongs to another selected World"),
        ));
    }
    Ok(Some(Previous {
        mount,
        manifest,
        marker,
    }))
}

fn damaged(error: &WorldError) -> bool {
    match error {
        WorldError::Io { source, .. } => matches!(
            source.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
        ),
        WorldError::Invalid(_) => true,
        _ => false,
    }
}

const SOURCE_BLOCK: u32 = TerrainLayout::PAGE_CELLS;

fn source_proof(terrain: &Terrain) -> ([u8; 32], Vec<[[u8; 32]; 2]>) {
    let mut hash = blake3::Hasher::new_derive_key("mundus.terrain-source/channels/v1");
    for value in terrain.origin.into_iter().chain([terrain.spacing]) {
        hash.update(&value.to_le_bytes());
    }
    for value in terrain.dimensions {
        hash.update(&value.to_le_bytes());
    }
    let [width, depth] = terrain.dimensions;
    let mut blocks = Vec::new();
    for z in (0..depth).step_by(SOURCE_BLOCK as usize) {
        for x in (0..width).step_by(SOURCE_BLOCK as usize) {
            let mut height = blake3::Hasher::new_derive_key("mundus.terrain-source/height/v1");
            let mut paint = blake3::Hasher::new_derive_key("mundus.terrain-source/paint/v1");
            let end = x.saturating_add(SOURCE_BLOCK).min(width) as usize;
            for row in z..z.saturating_add(SOURCE_BLOCK).min(depth) {
                let row_offset = row as usize * width as usize;
                for sample in &terrain.samples[row_offset + x as usize..row_offset + end] {
                    height.update(&sample.height.to_le_bytes());
                    paint.update(&sample.material.to_le_bytes());
                }
            }
            let block = [*height.finalize().as_bytes(), *paint.finalize().as_bytes()];
            hash.update(&block[0]);
            hash.update(&block[1]);
            blocks.push(block);
        }
    }
    (*hash.finalize().as_bytes(), blocks)
}

fn touches_source_change(
    [start, end]: [[u32; 2]; 2],
    [width, depth]: [u32; 2],
    changed: &[[bool; 2]],
    channel: usize,
    halo: u32,
) -> bool {
    let columns = width.div_ceil(SOURCE_BLOCK) as usize;
    let first = start.map(|value| value.saturating_sub(halo) / SOURCE_BLOCK);
    let last = [
        end[0].saturating_add(halo).min(width - 1) / SOURCE_BLOCK,
        end[1].saturating_add(halo).min(depth - 1) / SOURCE_BLOCK,
    ];
    (first[1]..=last[1]).any(|row| {
        let offset = row as usize * columns;
        changed[offset + first[0] as usize..=offset + last[0] as usize]
            .iter()
            .any(|value| value[channel])
    })
}

fn to_bytes(manifest: &Manifest) -> Result<Vec<u8>, WorldError> {
    serde_json::to_vec(manifest).map_err(|source| WorldError::Json {
        record: "prepared terrain manifest",
        source,
    })
}

fn staging<'a>(
    stage: &'a mut Option<tempfile::TempDir>,
    directory: &Path,
) -> Result<&'a Path, WorldError> {
    if stage.is_none() {
        *stage = Some(tempfile::tempdir_in(directory).map_err(|error| io_error(INDEX_KEY, error))?);
    }
    Ok(stage.as_ref().expect("terrain staging directory").path())
}

fn write(root: &Path, key: &str, bytes: &[u8]) -> Result<(), WorldError> {
    crate::staged_file(root, key)
        .and_then(|mut file| io::Write::write_all(&mut file, bytes))
        .map_err(|error| io_error(key, error))
}

fn invalid(message: impl Into<String>) -> WorldError {
    WorldError::Invalid(message.into())
}

fn io_error(key: &str, source: io::Error) -> WorldError {
    WorldError::Io {
        key: key.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests;
