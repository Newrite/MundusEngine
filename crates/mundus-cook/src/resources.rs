//! Prepare independently registered model and image resources from accepted mounts.

mod cache;
mod source;

use std::{collections::BTreeMap, io, ops::Range, path::Path, sync::Arc};

use mundus_records::{PackageId, RecordKey, storage::RecordStore};
use mundus_vfs::{Mount, ResourceFingerprint, Vfs};
use mundus_world::{
    MeshAsset, TextureAsset, TextureFormat, WorldIndex,
    records_native::{
        ImageSource, ModelSource, PreparedModel, ResourceBindings, resource_definitions,
    },
};

use self::{cache::Cache, source::Sources};
use crate::{
    cache::ProductStats,
    resource_import::{GlbSurface, import_glb, import_png, inspect_glb},
};

pub const MESH_PREFIX: &str = "native-resources/mesh/";
pub const IMAGE_PREFIX: &str = "native-resources/image/";

#[derive(Default)]
pub struct PreparationStats {
    pub model_metadata: ProductStats,
    pub model_geometry: ProductStats,
    pub image_mips: ProductStats,
    pub source_fingerprint_read_bytes: u64,
    pub source_decode_read_bytes: u64,
    pub cache_receipt_read_bytes: u64,
    pub packed_payloads_written: usize,
    pub packed_bytes_written: u64,
}

pub struct AcceptedSource {
    pub mount: usize,
    pub path: String,
    pub fingerprint: ResourceFingerprint,
    pub provider: Option<PackageId>,
}

pub struct ResourceSelection {
    pub record_provider: PackageId,
    pub source: AcceptedSource,
    pub private_image: Option<AcceptedSource>,
    pub prepared_payload: Option<String>,
}

pub struct PreparedResources {
    pack: Option<Mount>,
    meshes: BTreeMap<String, MeshAsset>,
    images: BTreeMap<String, TextureAsset>,
    bindings: ResourceBindings,
    selections: BTreeMap<RecordKey, ResourceSelection>,
    stats: PreparationStats,
}

impl PreparedResources {
    pub fn mount(&self, vfs: &Vfs) -> io::Result<Vfs> {
        match &self.pack {
            Some(pack) => vfs.with_private_native_resources(pack.clone()),
            None => Ok(vfs.clone()),
        }
    }

    pub fn project(
        &self,
        header: &Arc<WorldIndex>,
    ) -> io::Result<(Arc<WorldIndex>, ResourceBindings)> {
        if header
            .meshes
            .iter()
            .any(|mesh| mesh.key.starts_with(MESH_PREFIX))
            || header
                .textures
                .iter()
                .any(|image| image.key.starts_with(IMAGE_PREFIX))
        {
            return Err(invalid(
                "world header uses the private native resource namespace",
            ));
        }
        if self.meshes.is_empty() && self.images.is_empty() {
            return Ok((Arc::clone(header), self.bindings.clone()));
        }
        let mut effective = (**header).clone();
        effective.meshes.extend(self.meshes.values().cloned());
        effective.textures.extend(self.images.values().cloned());
        Ok((Arc::new(effective), self.bindings.clone()))
    }

    pub fn stats(&self) -> &PreparationStats {
        &self.stats
    }

    pub fn selections(&self) -> &BTreeMap<RecordKey, ResourceSelection> {
        &self.selections
    }

    fn empty() -> Self {
        Self {
            pack: None,
            meshes: BTreeMap::new(),
            images: BTreeMap::new(),
            bindings: ResourceBindings::default(),
            selections: BTreeMap::new(),
            stats: PreparationStats::default(),
        }
    }
}

/// Mount ranges follow the accepted profile from low to high precedence. An
/// empty range represents an accepted package without any physical asset mount.
pub fn prepare(
    vfs: &Vfs,
    owners: &BTreeMap<PackageId, Range<usize>>,
    records: &RecordStore,
    cache_root: &Path,
) -> io::Result<PreparedResources> {
    prepare_with_budget(vfs, owners, records, cache_root, crate::cli_host_budget())
}

/// Prepare resources within the caller's current startup host-memory grant.
pub fn prepare_with_budget(
    vfs: &Vfs,
    owners: &BTreeMap<PackageId, Range<usize>>,
    records: &RecordStore,
    cache_root: &Path,
    host_bytes: u64,
) -> io::Result<PreparedResources> {
    let definitions = resource_definitions(records).map_err(invalid)?;
    let sources = Sources::new(vfs, owners, &definitions.public_paths, host_bytes)?;
    let mut prepared = PreparedResources::empty();
    if definitions.models.is_empty() && definitions.images.values().all(|image| image.prepared) {
        return Ok(prepared);
    }
    let mut cache = Cache::open(cache_root, host_bytes)?;
    for (key, image) in &definitions.images {
        if image.prepared {
            continue;
        }
        let source = sources.public(key, &image.package, &image.payload)?;
        let texture = prepare_image(&mut cache, &mut prepared, &source, image.interpretation)
            .map_err(|error| source.diagnostic(key, error))?;
        prepared.selections.insert(
            key.clone(),
            ResourceSelection {
                record_provider: image.package.clone(),
                source: sources.accepted(&source, &image.package),
                private_image: None,
                prepared_payload: Some(texture.clone()),
            },
        );
        prepared
            .bindings
            .image_textures
            .insert(key.clone(), texture);
    }
    for (key, model) in &definitions.models {
        prepare_model(
            &mut cache,
            &mut prepared,
            &sources,
            &definitions.images,
            key,
            model,
        )?;
    }
    let (mount, written, receipt_read_bytes) = cache.finish()?;
    prepared.pack = Some(mount);
    (
        prepared.stats.source_fingerprint_read_bytes,
        prepared.stats.source_decode_read_bytes,
    ) = sources.read_bytes();
    prepared.stats.cache_receipt_read_bytes = receipt_read_bytes;
    prepared.stats.packed_payloads_written = written.written_entries;
    prepared.stats.packed_bytes_written = written.written_bytes;
    Ok(prepared)
}

fn prepare_model(
    cache: &mut Cache,
    prepared: &mut PreparedResources,
    sources: &Sources<'_>,
    images: &BTreeMap<RecordKey, ImageSource>,
    key: &RecordKey,
    model: &ModelSource,
) -> io::Result<()> {
    let source = sources.public(key, &model.package, &model.payload)?;
    let source_key = digest_key("mundus/glb-surface/v3", &source.fingerprint.digest, &[]);
    let mut bytes = None;
    let (surface, built) = cache
        .metadata(&format!("scene/{source_key}"), || {
            let source_bytes = source.read()?;
            let parsed = inspect_glb(&source_bytes, source.decode_budget())?;
            bytes = Some(source_bytes);
            Ok(parsed)
        })
        .map_err(|error| source.diagnostic(key, error))?;
    count(&mut prepared.stats.model_metadata, built);
    let surface: GlbSurface = surface;
    let mesh_key = digest_key(
        "mundus/rigid-glb-geometry/v1",
        &surface.geometry_fingerprint,
        &[],
    );
    let geometry_body = format!("{MESH_PREFIX}{mesh_key}.mesh");
    if !prepared.meshes.contains_key(&geometry_body) {
        let (mesh, built) = cache
            .product(
                &format!("geometry/{mesh_key}"),
                &geometry_body,
                |mesh: &MeshAsset| {
                    if mesh.key != geometry_body {
                        return None;
                    }
                    mesh.validate().ok()?;
                    mesh.byte_len()
                },
                || {
                    let bytes = match bytes {
                        Some(bytes) => bytes,
                        None => source.read()?,
                    };
                    import_glb(
                        &bytes,
                        &format!("model-{mesh_key}"),
                        &geometry_body,
                        source.decode_budget(),
                    )
                },
            )
            .map_err(|error| source.diagnostic(key, error))?;
        count(&mut prepared.stats.model_geometry, built);
        prepared.meshes.insert(geometry_body.clone(), mesh);
    }
    let uri_bindings = source
        .normalized_bindings(&model.images)
        .map_err(|error| source.diagnostic(key, error))?;
    let mut private_image = None;
    let base_color_texture = surface
        .base_color_uri
        .as_deref()
        .map(|uri| {
            let resolved = source.relative(uri)?;
            if let Some(image) = uri_bindings.get(&resolved) {
                let definition = images.get(*image).ok_or_else(|| {
                    invalid(format!("URI {uri:?} has no accepted public image {image}"))
                })?;
                if definition.interpretation != TextureFormat::BaseColorSrgb {
                    return Err(invalid(format!(
                        "URI {uri:?} expects an sRGB color image, found {image}"
                    )));
                }
                return if definition.prepared {
                    Ok(definition.payload.clone())
                } else {
                    prepared
                        .bindings
                        .image_textures
                        .get(*image)
                        .cloned()
                        .ok_or_else(|| {
                            invalid(format!("URI {uri:?} needs prepared public image {image}"))
                        })
                };
            }
            let private = sources.private(source.mount, resolved)?;
            private_image = Some(sources.accepted(&private, &model.package));
            prepare_image(cache, prepared, &private, TextureFormat::BaseColorSrgb)
        })
        .transpose()
        .map_err(|error| source.diagnostic(key, error))?;

    let metallic_roughness_texture =
        prepare_constant_metallic_roughness(cache, prepared, surface.metallic_roughness)
            .map_err(|error| source.diagnostic(key, error))?;
    prepared.bindings.models.insert(
        key.clone(),
        PreparedModel {
            mesh: geometry_body.clone(),
            slot: surface.slot,
            color: surface.color,
            alpha: surface.alpha,
            base_color_texture,
            metallic_roughness_texture,
        },
    );
    prepared.selections.insert(
        key.clone(),
        ResourceSelection {
            record_provider: model.package.clone(),
            source: sources.accepted(&source, &model.package),
            private_image,
            prepared_payload: Some(geometry_body),
        },
    );
    Ok(())
}

fn prepare_constant_metallic_roughness(
    cache: &mut Cache,
    prepared: &mut PreparedResources,
    [metallic, roughness]: [f32; 2],
) -> io::Result<Option<String>> {
    if metallic == 0.0 && roughness == 0.85 {
        return Ok(None);
    }
    let [metallic, roughness] = [metallic, roughness].map(|value| (value * 255.0).round() as u8);
    let texel = [255, roughness, metallic, 255];
    let fingerprint = ResourceFingerprint::from_bytes(&texel);
    let key = digest_key(
        "mundus/constant-metallic-roughness/v1",
        &fingerprint.digest,
        &[],
    );
    let format = TextureFormat::MetallicRoughness;
    let body = format!("{IMAGE_PREFIX}{key}{}", format.extension());
    if !prepared.images.contains_key(&body) {
        let descriptor = TextureAsset {
            id: format!("image-{key}"),
            key: body.clone(),
            format,
            width: 1,
            height: 1,
        };
        let (descriptor, _) = cache.product(
            &format!("material/{key}"),
            &body,
            |asset: &TextureAsset| (asset == &descriptor).then_some(4),
            || Ok((descriptor.clone(), texel.to_vec())),
        )?;
        prepared.images.insert(body.clone(), descriptor);
    }
    Ok(Some(body))
}

fn prepare_image(
    cache: &mut Cache,
    prepared: &mut PreparedResources,
    source: &source::Source<'_>,
    format: TextureFormat,
) -> io::Result<String> {
    let interpretation = match format {
        TextureFormat::BaseColorSrgb => b"srgb",
        TextureFormat::NormalXy => b"norm",
        TextureFormat::MetallicRoughness => b"mtrl",
    };
    let key = digest_key(
        "mundus/png-tight-mips/v1",
        &source.fingerprint.digest,
        interpretation,
    );
    let body = format!("{IMAGE_PREFIX}{key}{}", format.extension());
    if !prepared.images.contains_key(&body) {
        let (descriptor, built) = cache.product(
            &format!("mips/{key}"),
            &body,
            |asset: &TextureAsset| {
                if asset.key != body || asset.format != format {
                    return None;
                }
                Some(asset.layout()?.byte_len())
            },
            || {
                let bytes = source.read()?;
                import_png(
                    &bytes,
                    &format!("image-{key}"),
                    &body,
                    format,
                    source.decode_budget(),
                )
            },
        )?;
        count(&mut prepared.stats.image_mips, built);
        prepared.images.insert(body.clone(), descriptor);
    }
    Ok(body)
}

fn digest_key(recipe: &str, digest: &[u8; 32], parameters: &[u8]) -> String {
    blake3::Hasher::new_derive_key(recipe)
        .update(digest)
        .update(parameters)
        .finalize()
        .to_hex()
        .to_string()
}

fn count(product: &mut ProductStats, built: bool) {
    if built {
        product.built += 1;
    } else {
        product.reused += 1;
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
    use mundus_records::{
        Operation,
        storage::{AUTHORING_KEY, OperationDocument, PackageDocument},
    };
    use serde_json::json;

    use super::*;

    #[test]
    fn a_small_host_grant_reuses_checked_mips_but_cannot_import_changed_source() {
        let temporary = tempfile::tempdir().unwrap();
        let overlay = temporary.path().join("overlay");
        let package: PackageId = "test.budget".parse().unwrap();
        let mut document = PackageDocument::empty(package.clone());
        document.requires.insert("mundus.core".parse().unwrap(), 1);
        let key = document.allocate_key().unwrap();
        document.records.push(OperationDocument {
            key,
            schema: "mundus.native.image".parse().unwrap(),
            version: 1,
            editor_id: None,
            op: Operation::Put,
            value: Some(json!({
                "payload": "colors/noise.png", "interpretation": "base_color_srgb",
            })),
        });
        fs::create_dir_all(overlay.join("records")).unwrap();
        fs::create_dir_all(overlay.join("colors")).unwrap();
        fs::write(
            overlay.join(AUTHORING_KEY),
            mundus_records::authoring::render(&document),
        )
        .unwrap();
        let source_key = "colors/noise.png";
        let image = overlay.join(source_key);
        let mut pixels = opaque_noise();
        save_png(&image, &pixels);

        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let packed = temporary.path().join("pack");
        let overlay_source = Vfs::new(vec![Mount::loose(&overlay).unwrap()]);
        let authored_records = Vfs::new(vec![
            Mount::loose(&base).unwrap(),
            Mount::loose(&overlay).unwrap(),
        ]);
        let registry = crate::records::registry().unwrap();
        let store = RecordStore::open_for_cooking(&authored_records, &registry)
            .unwrap()
            .unwrap();
        let open = || {
            mundus_vfs::publish(&overlay_source, &packed).unwrap();
            Vfs::new(vec![
                Mount::loose(&base).unwrap(),
                Mount::packed(&packed).unwrap(),
            ])
        };
        let original = open();
        let owners = BTreeMap::from([(package, 1..2)]);
        let cache = temporary.path().join("cache");
        let tight_grant = 4096;
        assert!(original.resource_len(source_key).unwrap() > tight_grant);

        let cold = prepare_with_budget(&original, &owners, &store, &cache, 1 << 20).unwrap();
        assert_eq!(cold.stats().image_mips.built, 1);
        let warm = prepare_with_budget(&original, &owners, &store, &cache, tight_grant).unwrap();
        let stats = warm.stats();
        assert_eq!(stats.image_mips.reused, 1);
        assert_eq!(
            stats.source_fingerprint_read_bytes + stats.source_decode_read_bytes,
            0
        );
        assert_eq!(stats.packed_bytes_written, 0);
        assert!(stats.cache_receipt_read_bytes > 0);

        pixels[0] ^= 0x01;
        save_png(&image, &pixels);
        let changed = open();
        let Err(error) = prepare_with_budget(&changed, &owners, &store, &cache, tight_grant) else {
            panic!("changed source exceeded its grant");
        };
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        assert!(
            error
                .to_string()
                .contains("current source grant is 4096 bytes")
        );
        let previous =
            prepare_with_budget(&original, &owners, &store, &cache, tight_grant).unwrap();
        assert_eq!(previous.stats().image_mips.reused, 1);
        assert_eq!(previous.stats().packed_bytes_written, 0);
    }

    fn opaque_noise() -> Vec<u8> {
        let mut state = 0x8723_42B5u32;
        let mut pixels = vec![255; 128 * 128 * 4];
        for pixel in pixels.chunks_exact_mut(4) {
            for value in &mut pixel[..3] {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *value = state as u8;
            }
        }
        pixels
    }

    fn save_png(path: &Path, pixels: &[u8]) {
        PngEncoder::new(fs::File::create(path).unwrap())
            .write_image(pixels, 128, 128, ExtendedColorType::Rgba8)
            .unwrap();
    }
}
