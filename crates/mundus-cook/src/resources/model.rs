use std::{collections::BTreeMap, io};

use mundus_records::RecordKey;
use mundus_world::{
    MeshAsset, TextureAsset, TextureFormat,
    records_native::{ImageSource, ModelSource, PreparedModel, PreparedModelSlot},
};

use super::{
    AcceptedSource, MESH_PREFIX, PreparedResources, PreparedSlotSelection, ResourceSelection,
    cache::Cache,
    count, digest_key, invalid, prepare_image,
    source::{Source, Sources},
};
use crate::resource_import::{GlbGeometry, GlbSurface};

pub(super) fn prepare_model(
    cache: &mut Cache,
    prepared: &mut PreparedResources,
    sources: &Sources<'_>,
    images: &BTreeMap<RecordKey, ImageSource>,
    key: &RecordKey,
    model: &ModelSource,
) -> io::Result<()> {
    let source = sources.public(key, &model.package, &model.payload)?;
    prepare_from_source(cache, prepared, sources, images, key, model, &source)
        .map_err(|error| source.diagnostic(key, error))
}

fn prepare_from_source(
    cache: &mut Cache,
    prepared: &mut PreparedResources,
    sources: &Sources<'_>,
    images: &BTreeMap<RecordKey, ImageSource>,
    key: &RecordKey,
    model: &ModelSource,
    source: &Source<'_>,
) -> io::Result<()> {
    let source_key = digest_key("mundus/glb-surface/v4", &source.fingerprint.digest, &[]);
    let (surfaces, geometry) = {
        let receipt = format!("scene/{source_key}");
        let bytes;
        let (surfaces, indexed): (Vec<GlbSurface>, _) = match cache.receipt(&receipt)? {
            Some(surfaces) => {
                count(&mut prepared.stats.model_metadata, false);
                (surfaces, None)
            }
            None => {
                bytes = source.read()?;
                let indexed = GlbGeometry::open(&bytes, source.decode_budget())?;
                let surfaces = indexed.surfaces().cloned().collect();
                cache.write_receipt(&receipt, &surfaces)?;
                count(&mut prepared.stats.model_metadata, true);
                (surfaces, Some(indexed))
            }
        };
        let products = prepare_geometry(cache, prepared, source, &surfaces, indexed.as_ref())?;
        (surfaces, products)
    };
    let uri_bindings = source.normalized_bindings(&model.images)?;
    let mut private_images = BTreeMap::<String, (AcceptedSource, String)>::new();
    let mut slots = Vec::with_capacity(surfaces.len());
    for (surface, mesh) in surfaces.into_iter().zip(geometry) {
        let base_color_texture = surface
            .base_color_uri
            .as_deref()
            .map(|uri| {
                let resolved = source.relative(uri)?;
                if let Some(image) = uri_bindings.get(&resolved) {
                    return public_texture(prepared, images, image, uri);
                }
                if let Some((_, texture)) = private_images.get(&resolved) {
                    return Ok(texture.clone());
                }
                let private = sources.private(source.mount, resolved.clone())?;
                let texture =
                    prepare_image(cache, prepared, &private, TextureFormat::BaseColorSrgb)?;
                private_images.insert(
                    resolved,
                    (sources.accepted(&private, &model.package), texture.clone()),
                );
                Ok(texture)
            })
            .transpose()
            .map_err(|error: io::Error| slot_error(surface.slot.as_deref(), error))?;
        let metallic_roughness_texture =
            prepare_constant_metallic_roughness(cache, prepared, surface.metallic_roughness)
                .map_err(|error| slot_error(surface.slot.as_deref(), error))?;
        slots.push(PreparedModelSlot {
            mesh,
            slot: surface.slot,
            color: surface.color,
            alpha: surface.alpha,
            base_color_texture,
            metallic_roughness_texture,
        });
    }

    let bounds = slots
        .iter()
        .map(|slot| prepared.meshes[&slot.mesh].bounds)
        .reduce(|bounds, next| bounds.union(next))
        .ok_or_else(|| invalid("prepared model has no mesh slots"))?;
    let prepared_slots = slots
        .iter()
        .map(|slot| PreparedSlotSelection {
            slot: slot.slot.clone(),
            mesh: slot.mesh.clone(),
        })
        .collect();
    let prepared_payload = match slots.as_slice() {
        [slot] => Some(slot.mesh.clone()),
        _ => None,
    };
    prepared
        .bindings
        .models
        .insert(key.clone(), PreparedModel { slots, bounds });
    prepared.selections.insert(
        key.clone(),
        ResourceSelection {
            record_provider: model.package.clone(),
            source: sources.accepted(source, &model.package),
            private_images: private_images
                .into_values()
                .map(|(source, _)| source)
                .collect(),
            prepared_payload,
            prepared_slots,
        },
    );
    Ok(())
}

struct MeshProduct {
    id: String,
    body: String,
    receipt: String,
}

impl MeshProduct {
    fn new(surface: &GlbSurface) -> Self {
        let key = digest_key(
            "mundus/rigid-glb-geometry/v1",
            &surface.geometry_fingerprint,
            &[],
        );
        Self {
            id: format!("model-{key}"),
            body: format!("{MESH_PREFIX}{key}.mesh"),
            receipt: format!("geometry/{key}"),
        }
    }

    fn byte_len(&self, mesh: &MeshAsset) -> Option<u64> {
        if mesh.key != self.body || mesh.id != self.id {
            return None;
        }
        mesh.validate().ok()?;
        mesh.byte_len()
    }
}

fn prepare_geometry(
    cache: &mut Cache,
    prepared: &mut PreparedResources,
    source: &Source<'_>,
    surfaces: &[GlbSurface],
    indexed: Option<&GlbGeometry<'_>>,
) -> io::Result<Vec<String>> {
    let products: Vec<_> = surfaces.iter().map(MeshProduct::new).collect();
    let mut missing = BTreeMap::new();
    for (surface, product) in surfaces.iter().zip(&products) {
        if prepared.meshes.contains_key(&product.body) || missing.contains_key(&product.body) {
            continue;
        }
        let retained = cache
            .prepared_product(&product.receipt, &product.body, |asset| {
                product.byte_len(asset)
            })
            .map_err(|error| slot_error(surface.slot.as_deref(), error))?;
        match retained {
            Some(mesh) => {
                count(&mut prepared.stats.model_geometry, false);
                prepared.meshes.insert(product.body.clone(), mesh);
            }
            None => {
                missing.insert(&product.body, (surface.slot.as_deref(), product));
            }
        }
    }
    if !missing.is_empty() {
        let bytes;
        let reopened;
        let geometry = match indexed {
            Some(geometry) => geometry,
            None => {
                bytes = source.read()?;
                reopened = GlbGeometry::open(&bytes, source.decode_budget())?;
                &reopened
            }
        };
        for (slot, product) in missing.into_values() {
            let (mesh, bytes) = geometry
                .import_slot(slot, &product.id, &product.body)
                .map_err(|error| slot_error(slot, error))?;
            cache.stage_product(&product.receipt, &product.body, &mesh, bytes, |asset| {
                product.byte_len(asset)
            })?;
            count(&mut prepared.stats.model_geometry, true);
            prepared.meshes.insert(product.body.clone(), mesh);
        }
    }
    Ok(products.into_iter().map(|product| product.body).collect())
}

fn public_texture(
    prepared: &PreparedResources,
    images: &BTreeMap<RecordKey, ImageSource>,
    image: &RecordKey,
    uri: &str,
) -> io::Result<String> {
    let definition = images
        .get(image)
        .ok_or_else(|| invalid(format!("URI {uri:?} has no accepted public image {image}")))?;
    if definition.interpretation != TextureFormat::BaseColorSrgb {
        return Err(invalid(format!(
            "URI {uri:?} expects an sRGB color image, found {image}"
        )));
    }
    if definition.prepared {
        return Ok(definition.payload.clone());
    }
    prepared
        .bindings
        .image_textures
        .get(image)
        .cloned()
        .ok_or_else(|| invalid(format!("URI {uri:?} needs prepared public image {image}")))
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
    let digest = blake3::hash(&texel);
    let key = digest_key(
        "mundus/constant-metallic-roughness/v1",
        digest.as_bytes(),
        &[],
    );
    let format = TextureFormat::MetallicRoughness;
    let body = format!("{}{key}{}", super::IMAGE_PREFIX, format.extension());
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

fn slot_error(slot: Option<&str>, error: io::Error) -> io::Error {
    match slot {
        Some(slot) => io::Error::new(error.kind(), format!("slot {slot:?}: {error}")),
        None => error,
    }
}
