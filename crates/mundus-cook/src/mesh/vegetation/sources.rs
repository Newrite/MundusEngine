//! Cooked vegetation products keyed by the effective authored inputs.

use std::{
    collections::BTreeMap,
    error::Error,
    io::{self, Write},
    path::Path,
};

use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::TextureFormat;
use serde::{Deserialize, Serialize};

use super::{Inputs, PRODUCT_NAMESPACE, Product};

pub const CATALOG_KEY: &str = "vegetation-lods/catalog.json";
const VERSION: u32 = 2;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    len: u64,
    digest: [u8; 32],
}

impl From<ResourceFingerprint> for Stamp {
    fn from(value: ResourceFingerprint) -> Self {
        Self {
            len: value.len,
            digest: value.digest,
        }
    }
}

impl Stamp {
    fn current(self, source: &Vfs, key: &str, expected_len: u64) -> io::Result<bool> {
        if self.len != expected_len {
            return Ok(false);
        }
        let fingerprint = match source.resource_fingerprint(key, expected_len) {
            Ok(verified) => verified.fingerprint,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        Ok(fingerprint.len == self.len && fingerprint.digest == self.digest)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Group {
    pub(super) key: [u8; 32],
    // Membership at production is diagnostic. A prepared result follows its
    // input signature when another world-local alias shares those inputs.
    pub(super) base_ids: Vec<String>,
    pub(super) product: Option<ProductReceipt>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProductReceipt {
    pub(super) mesh: mundus_world::MeshAsset,
    pub(super) trimmed: bool,
    pub(super) opaque: Option<(usize, mundus_world::TextureAsset)>,
    mesh_body: Stamp,
    texture_body: Option<Stamp>,
}

impl ProductReceipt {
    pub(super) fn new(
        product: Product,
        mesh: ResourceFingerprint,
        texture: Option<ResourceFingerprint>,
    ) -> Self {
        Self {
            mesh: product.mesh,
            trimmed: product.trimmed,
            opaque: product.opaque,
            mesh_body: mesh.into(),
            texture_body: texture.map(Into::into),
        }
    }

    pub(super) fn current(
        &self,
        source: &Vfs,
        input: &Inputs<'_>,
        key: [u8; 32],
    ) -> Result<bool, Box<dyn Error>> {
        let id = format!("veg-{}", blake3::Hash::from_bytes(key).to_hex());
        let Some(mesh_bytes) = self.mesh.byte_len() else {
            return Ok(false);
        };
        if self.mesh.validate().is_err()
            || self.mesh.id != id
            || self.mesh.key != format!("{PRODUCT_NAMESPACE}/{id}.mesh")
            || self.mesh.bounds != input.mesh.bounds
            || self.mesh.tangents != input.mesh.tangents
            || self.mesh.skin.is_some()
            || self.mesh.lods.first() != input.mesh.lods.first()
            || (self.trimmed && self.mesh.lods.len() <= 1)
            || !self.mesh_body.current(source, &self.mesh.key, mesh_bytes)?
        {
            return Ok(false);
        }
        match (&self.opaque, self.texture_body) {
            (None, None) => Ok(self.trimmed),
            (Some((level, texture)), Some(stamp)) => {
                let Some(layout) = texture.layout() else {
                    return Ok(false);
                };
                Ok(input.allow_opaque
                    && *level > usize::from(self.trimmed)
                    && *level < self.mesh.lods.len()
                    && texture.id == id
                    && texture.key == format!("{PRODUCT_NAMESPACE}/{id}.rgba8")
                    && texture.format == TextureFormat::BaseColorSrgb
                    && stamp.current(source, &texture.key, layout.byte_len())?)
            }
            _ => Ok(false),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalogue {
    version: u32,
    world: String,
    groups: Vec<Group>,
}

pub(super) fn stage(
    output: &Path,
    world: &str,
    groups: Vec<Group>,
) -> Result<ResourceFingerprint, Box<dyn Error>> {
    let record = Catalogue {
        version: VERSION,
        world: world.into(),
        groups,
    };
    let bytes = serde_json::to_vec(&record)?;
    crate::staged_file(output, CATALOG_KEY)?.write_all(&bytes)?;
    Ok(ResourceFingerprint::from_bytes(&bytes))
}

pub(super) fn read(
    source: &Vfs,
    world: &str,
) -> Result<Option<BTreeMap<[u8; 32], Group>>, Box<dyn Error>> {
    let bytes = match source.read(CATALOG_KEY) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let catalogue: Catalogue =
        crate::decode_versioned_json(&bytes, "vegetation catalogue", VERSION)?;
    if catalogue.world != world {
        return Ok(None);
    }
    let mut groups = BTreeMap::new();
    for group in catalogue.groups {
        if groups.insert(group.key, group).is_some() {
            return Err("duplicate vegetation input signature".into());
        }
    }
    Ok(Some(groups))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mundus_vfs::Mount;
    use mundus_world::{
        BaseAlpha, LodCategories, NativeWorld, WORLD_INDEX_KEY, WorldIndex,
        records_native::authoring::{
            AuthoredGeometry, AuthoredMaterial, NativeAuthoring, open_generated_catalog,
        },
    };

    use super::*;

    #[test]
    fn vegetation_keeps_stock_identity_and_rejects_a_changed_foliage_source() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let authored = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
        let mut header = WorldIndex::from_bytes(&authored.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let mesh = header.meshes[0].clone();
        let texture = header.textures[0].clone();
        let mut records = NativeAuthoring::new("test.vegetation".parse().unwrap(), None).unwrap();
        let albedo = records.texture("mask", &texture).unwrap();
        header.record_bases = vec![
            records
                .base(
                    "foliage",
                    Some("fixture-origin".into()),
                    AuthoredGeometry::Mesh(mesh.key.clone()),
                    AuthoredMaterial {
                        alpha: BaseAlpha::Mask { cutoff: 0.5 },
                        base_color_texture: Some(albedo),
                        ..AuthoredMaterial::default()
                    },
                )
                .unwrap(),
        ];
        let root = tempfile::tempdir().unwrap();
        let stock = root.path().join("stock");
        let products = root.path().join("products");
        records.write(&stock, false).unwrap();
        for key in [&mesh.key, &texture.key] {
            let body = authored.read(key).unwrap();
            crate::staged_file(&stock, key)
                .unwrap()
                .write_all(&body)
                .unwrap();
        }
        let category = serde_json::json!({"version":1,"world":header.id,
            "categories":[{"id":"forest-tree","mesh_ids":[mesh.id]}]});
        crate::staged_file(&stock, &LodCategories::key(&header.id))
            .unwrap()
            .write_all(&serde_json::to_vec(&category).unwrap())
            .unwrap();
        let stock = Mount::loose(&stock).unwrap();
        let vfs = Vfs::new(vec![stock.clone()]);
        let catalog = open_generated_catalog(&header, &vfs).unwrap();
        let world = Arc::new(NativeWorld::new(Arc::new(header), catalog).unwrap());
        let input = Inputs {
            mesh: &mesh,
            texture: &texture,
            cutoff: 0.5,
            allow_opaque: true,
        };
        let key = input.fingerprints(&vfs).unwrap().key(&input).unwrap();
        let id = format!("veg-{}", blake3::Hash::from_bytes(key).to_hex());
        let product = Product {
            mesh: mundus_world::MeshAsset {
                key: format!("{PRODUCT_NAMESPACE}/{id}.mesh"),
                id: id.clone(),
                ..mesh.clone()
            },
            trimmed: true,
            opaque: None,
        };
        let body = vfs.read(&mesh.key).unwrap();
        crate::staged_file(&products, &product.mesh.key)
            .unwrap()
            .write_all(&body)
            .unwrap();
        stage(
            &products,
            &world.id,
            vec![Group {
                key,
                base_ids: vec!["foliage".into()],
                product: Some(ProductReceipt::new(
                    product,
                    ResourceFingerprint::from_bytes(&body),
                    None,
                )),
            }],
        )
        .unwrap();
        let products = Mount::loose(&products).unwrap();
        let vfs = Vfs::new(vec![stock.clone(), products.clone()]);
        let effective = super::super::open(&vfs, &world).unwrap().unwrap();
        assert!(Arc::ptr_eq(effective.header(), world.header()));
        assert_eq!(effective.bases(), world.bases());
        assert_eq!(
            effective.render_bases()[0].origin.as_deref(),
            Some("fixture-origin")
        );
        assert_eq!(
            effective.render_bases()[0].geometry,
            mundus_world::BaseGeometry::Mesh { mesh: id }
        );
        assert_eq!(
            effective.render_bases()[0].material_at(1),
            world.bases()[0].material_at(0)
        );
        let original = super::super::selection_key(&vfs, &world).unwrap();

        let mut changed = vfs.read(&texture.key).unwrap();
        changed[3] ^= 1;
        let overlay = root.path().join("overlay");
        crate::staged_file(&overlay, &texture.key)
            .unwrap()
            .write_all(&changed)
            .unwrap();
        let vfs = Vfs::new(vec![stock, products, Mount::loose(&overlay).unwrap()]);
        assert_ne!(super::super::selection_key(&vfs, &world).unwrap(), original);
        assert!(super::super::open(&vfs, &world).unwrap().is_none());
    }
}
