//! Authenticate current tier rows and load or build their regional visual product.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self as std_io, Read, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::hlod::forest_geometry::{ForestGeometry, ForestGeometryAsset};
use mundus_world::hlod::forest_visual::geometry::{
    VISUAL_FOREST_GEOMETRY_VERSION, VisualForestDonor, VisualForestMesh, build_visual_forest,
    visual_forest_spacing, visual_forest_working_bytes,
};
use mundus_world::hlod::node_packet::tier::{
    NodeTierDraw, NodeTierPayload, NodeTierPlan, NodeTierSlab,
};
use mundus_world::hlod::{HlodLevel, HlodNode};
use mundus_world::{BaseAlpha, MeshGeometry, TextureFormat, WorldError};

use super::{invalid, io};

pub mod catalogue;
mod packed;
mod product;

pub use packed::{VisualForestCookStats, cook_catalogue, cook_packed};
pub use product::{decode_product, encode_product};

struct VisualForestSource<'a> {
    ordinal: usize,
    draw: &'a NodeTierDraw,
    asset: &'a ForestGeometryAsset,
}

/// The exact current roster eligible for replacement. The view can use these
/// draw ordinals with the same plan and slabs without enumerating source IDs.
pub struct VisualForestInput<'a> {
    node: HlodNode,
    slabs: Vec<&'a NodeTierSlab>,
    draws: Vec<VisualForestSource<'a>>,
    fingerprint: [u8; 32],
    rows: u64,
    vertices: u64,
    indices: u64,
}

impl<'a> VisualForestInput<'a> {
    pub fn new(
        plan: &'a NodeTierPlan,
        slabs: &'a BTreeMap<HlodNode, Arc<NodeTierSlab>>,
        geometry: &'a ForestGeometry,
    ) -> Result<Option<Self>, WorldError> {
        let node = plan.node();
        let slabs = plan
            .slabs()
            .iter()
            .map(|receipt| {
                let address = HlodNode::new(HlodLevel::Cell256, receipt.cell)?;
                slabs
                    .get(&address)
                    .filter(|slab| {
                        slab.receipt() == receipt && slab.packet().matches_request(plan.request())
                    })
                    .map(Arc::as_ref)
                    .ok_or_else(|| invalid("visual forest requires its exact current tier slabs"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut hash = blake3::Hasher::new_derive_key("mundus-cook:visual-forest-input:v1");
        hash.update(&VISUAL_FOREST_GEOMETRY_VERSION.to_le_bytes());
        hash.update(&node.level().width_meters().to_le_bytes());
        hash.update(&visual_forest_spacing(node.level()).to_le_bytes());
        for coordinate in node.xz() {
            hash.update(&coordinate.to_le_bytes());
        }
        let mut draws = Vec::new();
        let mut rows = 0;
        let mut vertices = 0;
        let mut indices = 0;
        for (ordinal, draw) in plan.draws().iter().enumerate() {
            let asset = geometry
                .assets()
                .iter()
                .find(|asset| {
                    asset.mesh.id == draw.binding.mesh
                        && asset.source_material == draw.binding.material
                        && NodeTierPayload::from(asset.mesh_body.resource())
                            == draw.binding.mesh_body
                })
                .ok_or_else(|| invalid("visual forest draw has no current mesh donor"))?;
            if asset.mesh.skin.is_some() || matches!(asset.alpha, BaseAlpha::Blend { .. }) {
                continue;
            }
            let variant = draw.binding.variant_lod as usize;
            let Some(lod) = asset
                .mesh
                .lods
                .get(variant)
                .filter(|lod| lod.indices == draw.binding.indices.get())
            else {
                return Err(invalid("visual forest draw differs from its mesh donor"));
            };
            hash.update(b"mesh");
            hash.update(&draw.binding.mesh_body.digest);
            hash.update(&draw.binding.variant_lod.to_le_bytes());
            hash.update(&[u8::from(asset.texture.is_some())]);
            if let Some(texture) = &asset.texture {
                hash.update(&texture.body.digest);
                hash.update(&texture.asset.width.to_le_bytes());
                hash.update(&texture.asset.height.to_le_bytes());
            }
            for channel in asset.color {
                hash.update(&channel.to_le_bytes());
            }
            let draw_rows = draw
                .runs
                .iter()
                .map(|run| run.rows.len() as u64)
                .sum::<u64>();
            hash.update(&draw_rows.to_le_bytes());
            rows += draw_rows;
            vertices += draw_rows * u64::from(lod.vertices);
            indices += draw_rows * u64::from(lod.indices);
            for run in &draw.runs {
                let packet = slabs[run.slab as usize].packet();
                let range = run.rows.start as usize..run.rows.end as usize;
                // The run describes grouping, while the content key identifies
                // stable members and transforms independently of their row offsets.
                for (member, pose) in packet.members()[range.clone()]
                    .iter()
                    .zip(&packet.poses()[range])
                {
                    hash.update(&(member.id.len() as u64).to_le_bytes());
                    hash.update(member.id.as_bytes());
                    for value in pose.translation.into_iter().chain(pose.rotation) {
                        hash.update(&value.to_le_bytes());
                    }
                }
            }
            draws.push(VisualForestSource {
                ordinal,
                draw,
                asset,
            });
        }
        Ok((rows != 0).then(|| Self {
            node,
            slabs,
            draws,
            fingerprint: *hash.finalize().as_bytes(),
            rows,
            vertices,
            indices,
        }))
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    pub fn key(&self) -> String {
        format!("forest-visual/v1/{}.mesh", self.cache_name())
    }

    fn cache_name(&self) -> String {
        blake3::Hash::from_bytes(self.fingerprint)
            .to_hex()
            .to_string()
    }

    pub fn draws(&self) -> impl Iterator<Item = usize> + '_ {
        self.draws.iter().map(|source| source.ordinal)
    }

    pub fn source_rows(&self) -> u64 {
        self.rows
    }

    pub fn source_triangles(&self) -> u64 {
        self.indices / 3
    }

    pub fn source_vertices(&self) -> u64 {
        self.vertices
    }

    pub fn packed_bytes(&self, vfs: &Vfs) -> Result<Option<u64>, WorldError> {
        let key = self.key();
        match vfs.resource_len(&key) {
            Ok(len) => Ok(Some(len)),
            Err(error) if error.kind() == std_io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io(&key, error)),
        }
    }

    pub fn read(&self, vfs: &Vfs, max_bytes: u64) -> Result<Option<VisualForestMesh>, WorldError> {
        let Some(len) = self.packed_bytes(vfs)? else {
            return Ok(None);
        };
        let key = self.key();
        require_grant(&key, len, max_bytes)?;
        let bytes = vfs
            .read_range_exact_measured(&key, 0..len, len)
            .map_err(|error| io(&key, error))?;
        decode_product(self.fingerprint, &bytes.bytes).map(Some)
    }

    pub fn cached_bytes(&self, cache: &Path) -> Result<Option<u64>, WorldError> {
        let path = cache.join(self.cache_name());
        match path.metadata() {
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(error) if error.kind() == std_io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io(&path.to_string_lossy(), error)),
        }
    }

    pub fn read_cached(
        &self,
        cache: &Path,
        max_bytes: u64,
    ) -> Result<Option<VisualForestMesh>, WorldError> {
        let path = cache.join(self.cache_name());
        let read_error = |error| io(&path.to_string_lossy(), error);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std_io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(read_error(error)),
        };
        let len = file.metadata().map_err(read_error)?.len();
        require_grant(&path.to_string_lossy(), len, max_bytes)?;
        let mut bytes = Vec::new();
        file.take(len.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(read_error)?;
        if bytes.len() as u64 != len {
            return Ok(None);
        }
        // A damaged private cache entry can be rebuilt from the still-current source.
        Ok(decode_product(self.fingerprint, &bytes).ok())
    }

    pub fn write_cache(
        &self,
        cache: &Path,
        bytes: &[u8],
        current: impl Fn() -> bool,
    ) -> Result<bool, WorldError> {
        if !current() {
            return Ok(false);
        }
        let path = cache.join(self.cache_name());
        let write_error = |error| io(&path.to_string_lossy(), error);
        std::fs::create_dir_all(cache).map_err(write_error)?;
        let mut temporary = tempfile::NamedTempFile::new_in(cache).map_err(write_error)?;
        temporary.write_all(bytes).map_err(write_error)?;
        temporary.as_file().sync_all().map_err(write_error)?;
        if !current() {
            return Ok(false);
        }
        temporary
            .persist(&path)
            .map_err(|error| write_error(error.error))?;
        Ok(true)
    }

    pub fn working_bytes(&self) -> Result<u64, WorldError> {
        self.donor_working_bytes()?
            .checked_add(visual_forest_working_bytes(self.node, self.rows))
            .ok_or_else(|| invalid("visual forest construction memory overflow"))
    }

    fn donor_working_bytes(&self) -> Result<u64, WorldError> {
        let mut retained = 0u64;
        let mut scratch = 0u64;
        for source in &self.draws {
            let (range, body) = mesh_range(source)?;
            let bytes = range.end - range.start;
            let read = read_memory(range, body.len)?;
            let albedo = texture_range(source.asset)?
                .map(|(_, range, body)| read_memory(range, body.len))
                .transpose()?
                .unwrap_or_default();
            retained = retained
                .checked_add(bytes)
                .and_then(|n| n.checked_add(size_of::<(MeshGeometry, [f32; 3])>() as u64))
                .and_then(|n| {
                    n.checked_add(
                        (source.draw.runs.len() * size_of::<VisualForestDonor<'_>>()) as u64,
                    )
                })
                .ok_or_else(|| invalid("visual forest donor memory overflow"))?;
            scratch = scratch.max(read).max(albedo);
        }
        retained
            .checked_add(scratch)
            .ok_or_else(|| invalid("visual forest donor memory overflow"))
    }

    pub fn build(
        &self,
        vfs: &Vfs,
        working_bytes: u64,
        current: impl Fn() -> bool,
    ) -> Result<Option<VisualForestMesh>, WorldError> {
        let donor_bytes = self.donor_working_bytes()?;
        require_grant("visual forest construction", donor_bytes, working_bytes)?;
        let mut geometry = Vec::with_capacity(self.draws.len());
        for source in &self.draws {
            if !current() {
                return Ok(None);
            }
            let (range, fingerprint) = mesh_range(source)?;
            let mesh = &source.asset.mesh;
            let bytes = read_donor(vfs, &mesh.key, range, fingerprint)?;
            let mesh = mesh.decode_lod(source.draw.binding.variant_lod as usize, &bytes)?;
            drop(bytes);
            geometry.push((mesh, donor_color(vfs, source.asset)?));
        }
        let mut donors =
            Vec::with_capacity(self.draws.iter().map(|source| source.draw.runs.len()).sum());
        donors.extend(
            self.draws
                .iter()
                .zip(&geometry)
                .flat_map(|(source, (mesh, color))| {
                    source.draw.runs.iter().map(|run| {
                        let packet = self.slabs[run.slab as usize].packet();
                        VisualForestDonor {
                            mesh,
                            color: *color,
                            poses: &packet.poses()[run.rows.start as usize..run.rows.end as usize],
                        }
                    })
                }),
        );
        let geometry_grant = working_bytes - donor_bytes;
        let product =
            build_visual_forest(self.node, &donors, geometry_grant, current).map_err(|error| {
                match error {
                    WorldError::ReadGrant {
                        key,
                        required_bytes,
                        ..
                    } => WorldError::ReadGrant {
                        key,
                        required_bytes: required_bytes.saturating_add(donor_bytes),
                        available_bytes: working_bytes,
                    },
                    error => error,
                }
            })?;
        Ok(product.filter(|product| (product.geometry.indices.len() as u64) < self.indices))
    }
}

fn mesh_range(
    source: &VisualForestSource<'_>,
) -> Result<(Range<u64>, ResourceFingerprint), WorldError> {
    let range = source
        .asset
        .mesh
        .range(source.draw.binding.variant_lod as usize)
        .ok_or_else(|| invalid("visual forest mesh donor has no selected level"))?;
    Ok((range, source.asset.mesh_body.resource()))
}

fn texture_range(
    asset: &ForestGeometryAsset,
) -> Result<Option<(&str, Range<u64>, ResourceFingerprint)>, WorldError> {
    let Some(texture) = &asset.texture else {
        return Ok(None);
    };
    let layout = texture
        .asset
        .layout()
        .filter(|_| texture.asset.format == TextureFormat::BaseColorSrgb)
        .ok_or_else(|| invalid("invalid visual forest albedo layout"))?;
    let last = layout
        .tail(layout.mip_count() - 1)
        .expect("a validated texture has a final mip");
    Ok(Some((
        &texture.asset.key,
        last.range,
        texture.body.resource(),
    )))
}

fn read_memory(range: Range<u64>, body_len: u64) -> Result<u64, WorldError> {
    Vfs::range_read_memory_bound(range, body_len)
        .and_then(|bound| {
            bound
                .output_bytes
                .checked_add(bound.verification_scratch_bytes)
        })
        .ok_or_else(|| invalid("visual forest donor range exceeds its body"))
}

fn read_donor(
    vfs: &Vfs,
    key: &str,
    range: Range<u64>,
    body: ResourceFingerprint,
) -> Result<Vec<u8>, WorldError> {
    let current = vfs
        .resource_fingerprint(key, 0)
        .map_err(|error| io(key, error))?;
    if current.fingerprint != body {
        return Err(invalid(
            "visual forest donor no longer matches its authenticated body",
        ));
    }
    vfs.read_range_exact_measured(key, range, body.len)
        .map(|read| read.bytes)
        .map_err(|error| io(key, error))
}

fn donor_color(vfs: &Vfs, asset: &ForestGeometryAsset) -> Result<[f32; 3], WorldError> {
    let Some((key, range, body)) = texture_range(asset)? else {
        return Ok(asset.color);
    };
    let bytes = read_donor(vfs, key, range, body)?;
    Ok(std::array::from_fn(|channel| {
        asset.color[channel] * crate::texture::srgb_to_linear(bytes[channel])
    }))
}

fn require_grant(key: &str, required: u64, available: u64) -> Result<(), WorldError> {
    if required > available {
        return Err(WorldError::ReadGrant {
            key: key.into(),
            required_bytes: required,
            available_bytes: available,
        });
    }
    Ok(())
}
