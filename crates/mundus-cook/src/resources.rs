//! Prepare independently registered model and image resources from accepted mounts.

mod cache;
mod model;
mod source;

use std::{collections::BTreeMap, io, ops::Range, path::Path, sync::Arc};

use mundus_records::{PackageId, RecordKey, storage::RecordStore};
use mundus_vfs::{Mount, ResourceFingerprint, Vfs};
use mundus_world::{
    MeshAsset, TextureAsset, TextureFormat, WorldIndex,
    records_native::{ResourceBindings, resource_definitions},
};
use serde::Serialize;

use self::{cache::Cache, source::Sources};
use crate::{cache::ProductStats, resource_import::import_png};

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
    pub private_images: Vec<AcceptedSource>,
    pub prepared_payload: Option<String>,
    pub prepared_slots: Vec<PreparedSlotSelection>,
}

#[derive(Serialize)]
pub struct PreparedSlotSelection {
    pub slot: Option<String>,
    pub mesh: String,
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
                private_images: Vec::new(),
                prepared_payload: Some(texture.clone()),
                prepared_slots: Vec::new(),
            },
        );
        prepared
            .bindings
            .image_textures
            .insert(key.clone(), texture);
    }
    for (key, model) in &definitions.models {
        model::prepare_model(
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
    fn named_slots_share_one_model_and_reuse_geometry_after_a_private_color_edit() {
        let temporary = tempfile::tempdir().unwrap();
        let overlay = temporary.path().join("overlay");
        let package: PackageId = "test.slots".parse().unwrap();
        let mut document = PackageDocument::empty(package.clone());
        document.requires.insert("mundus.core".parse().unwrap(), 1);
        let key = document.allocate_key().unwrap();
        document.records.push(OperationDocument {
            key: key.clone(),
            schema: "mundus.native.model".parse().unwrap(),
            version: 1,
            editor_id: None,
            op: Operation::Put,
            value: Some(json!({"payload": "models/fixture.glb"})),
        });
        for directory in ["records", "models", "textures"] {
            fs::create_dir_all(overlay.join(directory)).unwrap();
        }
        fs::write(
            overlay.join(AUTHORING_KEY),
            mundus_records::authoring::render(&document),
        )
        .unwrap();
        fs::write(overlay.join("models/fixture.glb"), two_slot_fixture()).unwrap();
        let stone = overlay.join("textures/stone.png");
        let brass = overlay.join("models/brass.png");
        save_pixel(&stone, [180, 90, 30, 255]);
        save_pixel(&brass, [214, 175, 0, 255]);

        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let authored = Vfs::new(vec![
            Mount::loose(&base).unwrap(),
            Mount::loose(&overlay).unwrap(),
        ]);
        let registry = crate::records::registry().unwrap();
        let store = RecordStore::open_for_cooking(&authored, &registry)
            .unwrap()
            .unwrap();
        let owners = BTreeMap::from([(package, 1..2)]);
        let cache = temporary.path().join("cache");
        let prepare = || prepare_with_budget(&authored, &owners, &store, &cache, 1 << 20).unwrap();
        let cold = prepare();
        assert_eq!(cold.stats().model_geometry.built, 2);
        assert_eq!(cold.stats().image_mips.built, 2);
        assert_eq!(cold.meshes.len(), 2);
        let original = &cold.bindings.models[&key];
        assert_eq!(
            original
                .slots
                .iter()
                .map(|slot| slot.slot.as_deref())
                .collect::<Vec<_>>(),
            [Some("brass"), Some("stone")],
        );
        assert_eq!(original.bounds.min, [0.0, 0.0, 0.0]);
        assert_eq!(original.bounds.max, [6.0, 6.0, 4.0]);
        let selection = &cold.selections()[&key];
        assert!(selection.prepared_payload.is_none());
        assert_eq!(selection.prepared_slots.len(), 2);
        assert_eq!(
            selection
                .private_images
                .iter()
                .map(|source| source.path.as_str())
                .collect::<Vec<_>>(),
            ["models/brass.png", "textures/stone.png"],
        );

        save_pixel(&stone, [181, 90, 30, 255]);
        let changed = prepare();
        assert_eq!(changed.stats().model_metadata.reused, 1);
        assert_eq!(changed.stats().model_geometry.built, 0);
        assert_eq!(changed.stats().model_geometry.reused, 2);
        assert_eq!(changed.stats().image_mips.built, 1);
        assert_eq!(changed.stats().image_mips.reused, 1);
        let replacement = &changed.bindings.models[&key];
        assert_eq!(original.bounds, replacement.bounds);
        assert_eq!(original.slots[0].mesh, replacement.slots[0].mesh);
        assert_eq!(original.slots[1].mesh, replacement.slots[1].mesh);
        assert_eq!(
            original.slots[0].base_color_texture,
            replacement.slots[0].base_color_texture
        );
        assert_ne!(
            original.slots[1].base_color_texture,
            replacement.slots[1].base_color_texture
        );
    }

    fn two_slot_fixture() -> Vec<u8> {
        crate::resource_import::fixture_glb(|document| {
            document["images"][0]["uri"] = json!("../textures/stone.png");
            document["images"]
                .as_array_mut()
                .unwrap()
                .push(json!({"uri": "brass.png"}));
            document["textures"]
                .as_array_mut()
                .unwrap()
                .push(json!({"source": 1, "sampler": 0}));
            let mut material = document["materials"][0].clone();
            material["extras"]["mundus"]["slot"] = json!("brass");
            material["pbrMetallicRoughness"]["baseColorTexture"]["index"] = json!(1);
            document["materials"].as_array_mut().unwrap().push(material);
            let mut mesh = document["meshes"][0].clone();
            mesh["primitives"][0]["material"] = json!(1);
            document["meshes"].as_array_mut().unwrap().push(mesh);
            document["nodes"]
                .as_array_mut()
                .unwrap()
                .push(json!({"mesh": 1, "translation": [5,0,0]}));
            document["scenes"][0]["nodes"] = json!([0, 1]);
        })
    }

    fn save_pixel(path: &Path, pixel: [u8; 4]) {
        PngEncoder::new(fs::File::create(path).unwrap())
            .write_image(&pixel, 1, 1, ExtendedColorType::Rgba8)
            .unwrap();
    }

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
