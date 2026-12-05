//! The checked native world view and optional derived draw variants.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::Deref,
    sync::Arc,
};

use crate::{
    BaseAlpha, BaseGeometry, BaseObject, LodMaterial, MeshAsset, Portal, Space, SpaceScene,
    TextureAsset, TextureFormat, WorldError, WorldIndex, invalid, records::validate_base_materials,
    records_native::NativeCatalog,
};

/// A checked immutable binding of world-local spatial IDs to native definitions.
#[derive(Clone, Debug)]
pub struct NativeWorld {
    source_header: Arc<WorldIndex>,
    header: Arc<WorldIndex>,
    catalog: Arc<NativeCatalog>,
    geometry: Arc<GeometryLookup>,
    variants: Option<Arc<DrawVariants>>,
    #[cfg(test)]
    test_bases: Option<Arc<[BaseObject]>>,
}

#[derive(Debug)]
struct DrawVariants {
    bases: Vec<BaseObject>,
    meshes: Vec<MeshAsset>,
    textures: Vec<TextureAsset>,
    mesh_slots: HashMap<String, usize>,
}

/// A checked derived mesh/tier selection from the vegetation recipe owner.
pub struct RenderVariant {
    pub bases: Vec<usize>,
    pub mesh: MeshAsset,
    pub trimmed: bool,
    pub opaque: Option<(usize, TextureAsset)>,
}

impl NativeWorld {
    pub fn new(header: Arc<WorldIndex>, catalog: Arc<NativeCatalog>) -> Result<Self, WorldError> {
        Self::new_with_source(Arc::clone(&header), header, catalog)
    }

    /// Bind an effective descriptor catalogue to the exact header it extends.
    pub fn new_with_source(
        header: Arc<WorldIndex>,
        source_header: Arc<WorldIndex>,
        catalog: Arc<NativeCatalog>,
    ) -> Result<Self, WorldError> {
        check_header_projection(&header, &source_header)?;
        catalog.check_world(&header).map_err(invalid)?;
        let geometry = Arc::new(GeometryLookup {
            bases: lookup(catalog.bases().iter().map(|base| base.id.as_str())),
            meshes: lookup(header.meshes.iter().map(|mesh| mesh.id.as_str())),
        });
        Ok(Self {
            source_header,
            header,
            catalog,
            geometry,
            variants: None,
            #[cfg(test)]
            test_bases: None,
        })
    }

    pub fn header(&self) -> &Arc<WorldIndex> {
        &self.header
    }

    /// The parsed input before adding descriptors prepared for the active profile.
    pub fn source_header(&self) -> &Arc<WorldIndex> {
        &self.source_header
    }

    pub fn catalog(&self) -> &Arc<NativeCatalog> {
        &self.catalog
    }

    /// Definition slots used by spatial bounds and stable binding identity.
    pub fn bases(&self) -> &[BaseObject] {
        #[cfg(test)]
        if let Some(bases) = &self.test_bases {
            return bases;
        }
        self.catalog.bases()
    }

    /// Effective base owners in placement order. Use `draw_parts` to read a
    /// multipart owner's per-slot material and mesh bindings.
    pub fn render_bases(&self) -> &[BaseObject] {
        self.variants
            .as_ref()
            .map_or_else(|| self.bases(), |v| v.bases.as_slice())
    }

    pub fn render_base(&self, slot: usize) -> Option<&BaseObject> {
        self.render_bases().get(slot)
    }

    /// One object remains one spatial base. Its independently prepared draw
    /// parts all use the parent alias, and each selects its own surface.
    pub fn draw_parts(&self, base: usize) -> &[BaseObject] {
        self.catalog
            .multipart_draws(base)
            .unwrap_or_else(|| self.render_base(base).map_or(&[], std::slice::from_ref))
    }

    pub fn stock_draw_parts(&self, base: usize) -> &[BaseObject] {
        self.catalog
            .multipart_draws(base)
            .unwrap_or_else(|| self.bases().get(base).map_or(&[], std::slice::from_ref))
    }

    pub fn draw_slot_name(&self, base: usize, part: usize) -> Option<&str> {
        self.catalog.draw_slot_name(base, part)
    }

    pub fn meshes(&self) -> &[MeshAsset] {
        self.variants
            .as_ref()
            .map_or(self.header.meshes.as_slice(), |v| v.meshes.as_slice())
    }

    pub fn textures(&self) -> &[TextureAsset] {
        self.variants
            .as_ref()
            .map_or(self.header.textures.as_slice(), |v| v.textures.as_slice())
    }

    pub fn base_slot(&self, id: &str) -> Option<usize> {
        self.geometry.bases.get(id).copied()
    }

    pub fn mesh_slot(&self, id: &str) -> Option<usize> {
        self.variants
            .as_ref()
            .map_or(&self.geometry.meshes, |v| &v.mesh_slots)
            .get(id)
            .copied()
    }

    /// Rebind checked definitions to another header with compatible authored resources.
    pub fn with_header(&self, header: Arc<WorldIndex>) -> Result<Self, WorldError> {
        self.with_headers(Arc::clone(&header), header)
    }

    pub fn with_headers(
        &self,
        header: Arc<WorldIndex>,
        source_header: Arc<WorldIndex>,
    ) -> Result<Self, WorldError> {
        if self.header.meshes == header.meshes && self.header.textures == header.textures {
            check_header_projection(&header, &source_header)?;
            self.catalog.check_world(&header).map_err(invalid)?;
            return Ok(Self {
                source_header,
                header,
                ..self.clone()
            });
        }
        Self::new_with_source(header, source_header, Arc::clone(&self.catalog))
    }

    /// Variant descriptors are accepted by the product owner before being installed here.
    /// Only the draw bindings are replaced; the stock geometry table still checks placements.
    pub fn with_render_variants(&self, variants: Vec<RenderVariant>) -> Result<Self, WorldError> {
        if variants.is_empty() {
            return Ok(Self {
                variants: None,
                ..self.clone()
            });
        }
        let mut bases = self.bases().to_vec();
        let mut meshes = self.header.meshes.clone();
        let mut textures = self.header.textures.clone();
        let mut assigned = BTreeSet::new();
        let mut mesh_ids: HashSet<_> = meshes.iter().map(|mesh| mesh.id.as_str()).collect();
        let mut texture_ids: HashSet<_> =
            textures.iter().map(|texture| texture.id.as_str()).collect();
        let mut payloads: HashSet<_> = meshes
            .iter()
            .map(|mesh| mesh.key.as_str())
            .chain(textures.iter().map(|asset| asset.key.as_str()))
            .collect();
        for variant in &variants {
            variant.mesh.validate()?;
            if !mesh_ids.insert(&variant.mesh.id) || !payloads.insert(&variant.mesh.key) {
                return Err(invalid(
                    "derived render mesh ID or payload is already declared",
                ));
            }
            if let Some((_, atlas)) = &variant.opaque {
                if atlas.format != TextureFormat::BaseColorSrgb
                    || atlas.layout().is_none()
                    || !texture_ids.insert(&atlas.id)
                    || !payloads.insert(&atlas.key)
                {
                    return Err(invalid("invalid or duplicate derived render atlas"));
                }
            }
        }
        textures.extend(
            variants
                .iter()
                .filter_map(|variant| variant.opaque.as_ref().map(|(_, atlas)| atlas.clone())),
        );
        let texture_formats: BTreeMap<_, _> =
            textures.iter().map(|a| (a.id.as_str(), a.format)).collect();
        for variant in variants {
            for slot in variant.bases {
                let base = bases
                    .get_mut(slot)
                    .ok_or_else(|| invalid("unknown render variant base slot"))?;
                let BaseGeometry::Mesh { mesh } = &base.geometry else {
                    return Err(invalid("render variants require a mesh base"));
                };
                let stock = &self.header.meshes[self.geometry.meshes[mesh]];
                if !assigned.insert(slot)
                    || stock.bounds != variant.mesh.bounds
                    || stock.skin != variant.mesh.skin
                {
                    return Err(invalid(
                        "render variant changes or repeats the stock placement geometry",
                    ));
                }
                if !base.lod_materials.is_empty() {
                    return Err(invalid(format!(
                        "derived render variant would replace authored tier surfaces for {}",
                        base.id
                    )));
                }
                let material = base.material_at(0);
                if variant.trimmed {
                    let trimmed = LodMaterial {
                        color: material.color,
                        alpha: material.alpha,
                        base_color_texture: material.base_color_texture.map(str::to_owned),
                        normal_texture: material.normal_texture.map(str::to_owned),
                        metallic_roughness_texture: material
                            .metallic_roughness_texture
                            .map(str::to_owned),
                    };
                    base.lod_materials.insert(1, trimmed);
                }
                if let Some((level, atlas)) = &variant.opaque {
                    base.lod_materials.insert(
                        *level,
                        LodMaterial {
                            color: base.color,
                            alpha: BaseAlpha::Opaque {},
                            base_color_texture: Some(atlas.id.clone()),
                            normal_texture: None,
                            metallic_roughness_texture: None,
                        },
                    );
                }
                base.geometry = BaseGeometry::Mesh {
                    mesh: variant.mesh.id.clone(),
                };
                validate_base_materials(base, Some(&variant.mesh), &texture_formats)?;
            }
            meshes.push(variant.mesh);
        }
        let mesh_slots = lookup(meshes.iter().map(|asset| asset.id.as_str()));
        Ok(Self {
            variants: Some(Arc::new(DrawVariants {
                bases,
                meshes,
                textures,
                mesh_slots,
            })),
            ..self.clone()
        })
    }

    /// Validate the payload read for the requested space against stock geometry.
    pub fn check_scene(&self, expected: &Space, scene: &SpaceScene) -> Result<(), WorldError> {
        scene.check_in_space(
            expected,
            self.representation,
            |id| self.geometry.base(self, id),
            |id| self.geometry.mesh(self, id),
        )
    }

    pub(crate) fn geometry_lookup(&self) -> Arc<GeometryLookup> {
        Arc::clone(&self.geometry)
    }

    pub(crate) fn replace_portal(&mut self, slot: usize, portal: &Portal) {
        let shared = Arc::ptr_eq(&self.header, &self.source_header);
        Arc::make_mut(&mut self.header).portals[slot].clone_from(portal);
        if shared {
            self.source_header = Arc::clone(&self.header);
        } else {
            Arc::make_mut(&mut self.source_header).portals[slot].clone_from(portal);
        }
    }

    /// Fixture inputs for algorithms tested below the Records projection boundary.
    #[cfg(test)]
    pub(crate) fn test_with_bases(mut header: WorldIndex, bases: Vec<BaseObject>) -> Self {
        header.record_bases = bases
            .iter()
            .enumerate()
            .map(|(slot, base)| crate::RecordBase {
                id: base.id.clone(),
                definition: format!("fixture.native:0x{:x}", slot + 1).parse().unwrap(),
                origin: base.origin.clone(),
            })
            .collect();
        let geometry = Arc::new(GeometryLookup {
            bases: lookup(bases.iter().map(|base| base.id.as_str())),
            meshes: lookup(header.meshes.iter().map(|mesh| mesh.id.as_str())),
        });
        let header = Arc::new(header);
        Self {
            source_header: Arc::clone(&header),
            header,
            catalog: Arc::default(),
            geometry,
            variants: None,
            test_bases: Some(bases.into()),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_edit(&mut self, edit: impl FnOnce(&mut WorldIndex, &mut Vec<BaseObject>)) {
        let mut header = (**self.header()).clone();
        let mut bases = self.bases().to_vec();
        edit(&mut header, &mut bases);
        *self = Self::test_with_bases(header, bases);
    }

    #[cfg(test)]
    pub(crate) fn test_open_packed(vfs: &mundus_vfs::Vfs) -> Arc<Self> {
        use mundus_records::{Registry, storage::RecordStore};
        let header =
            Arc::new(WorldIndex::from_bytes(&vfs.read(crate::WORLD_INDEX_KEY).unwrap()).unwrap());
        let catalog = if header.record_bases.is_empty() {
            NativeCatalog::default()
        } else {
            let store = RecordStore::open(vfs, &Registry::default())
                .unwrap()
                .unwrap();
            NativeCatalog::build(&header, &store, vfs, None).unwrap()
        };
        Arc::new(Self::new(header, Arc::new(catalog)).unwrap())
    }
}

fn check_header_projection(
    effective: &Arc<WorldIndex>,
    source: &Arc<WorldIndex>,
) -> Result<(), WorldError> {
    if Arc::ptr_eq(effective, source)
        || (effective.version == source.version
            && effective.representation == source.representation
            && effective.id == source.id
            && effective.spawn == source.spawn
            && effective.spaces == source.spaces
            && effective.portals == source.portals
            && effective.record_bases == source.record_bases
            && effective.meshes.starts_with(&source.meshes)
            && effective.textures.starts_with(&source.textures))
    {
        return Ok(());
    }
    Err(invalid(
        "prepared world must extend the authenticated header with mesh and texture descriptors",
    ))
}

impl Deref for NativeWorld {
    type Target = WorldIndex;
    fn deref(&self) -> &WorldIndex {
        &self.header
    }
}

#[derive(Debug)]
pub(crate) struct GeometryLookup {
    bases: HashMap<String, usize>,
    meshes: HashMap<String, usize>,
}

impl GeometryLookup {
    pub(crate) fn base<'a>(&self, index: &'a NativeWorld, id: &str) -> Option<&'a BaseObject> {
        self.bases.get(id).map(|&slot| &index.bases()[slot])
    }

    pub(crate) fn mesh<'a>(&self, index: &'a NativeWorld, id: &str) -> Option<&'a MeshAsset> {
        self.meshes.get(id).map(|&slot| &index.header.meshes[slot])
    }
}

fn lookup<'a>(ids: impl Iterator<Item = &'a str>) -> HashMap<String, usize> {
    ids.enumerate()
        .map(|(slot, id)| (id.to_owned(), slot))
        .collect()
}
