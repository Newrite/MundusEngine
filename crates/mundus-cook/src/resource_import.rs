//! Byte-based preparation of static models and images from package sources.

use std::{
    borrow::Cow,
    collections::{BTreeMap, btree_map::Entry},
    io::{self, Cursor},
};

use glam::{Mat3, Mat4, Quat, Vec3, Vec4};
use gltf::{
    Accessor, Document, Primitive, Semantic,
    accessor::{DataType, Dimensions},
    mesh::Mode,
    scene::Transform,
};
use mundus_world::{
    BaseAlpha, MeshAsset, MeshGeometry, MeshLod, MeshVertex, TextureAsset, TextureFormat,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GlbSurface {
    pub slot: Option<String>,
    /// External PNG URI as declared in the selected material. The package resolves it.
    pub base_color_uri: Option<String>,
    /// The sRGB representation of the GLB's linear RGB multiplier.
    pub color: [f32; 3],
    pub alpha: BaseAlpha,
    /// Linear scalar factors in metallic, roughness order.
    pub metallic_roughness: [f32; 2],
    /// Geometry inputs independent of the selected material and the source path.
    pub geometry_fingerprint: [u8; 32],
}

/// Index the scene once, then decode only the slots missing from the product cache.
pub(crate) struct GlbGeometry<'a> {
    source: StaticGlb<'a>,
    slots: Vec<GlbSlot>,
    available_bytes: u64,
}

impl<'a> GlbGeometry<'a> {
    pub(crate) fn open(bytes: &'a [u8], available_bytes: u64) -> io::Result<Self> {
        let (source, mut available_bytes) = StaticGlb::parse(bytes, available_bytes)?;
        let mut materials = BTreeMap::<Option<usize>, GlbSlot>::new();
        source.visit_primitives(|mesh, primitive, transform| {
            let material = primitive.material();
            let slot = match materials.entry(material.index()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(GlbSlot {
                    surface: inspect_material(&material)?,
                    primitives: Vec::new(),
                    counts: GeometryCounts::default(),
                }),
            };
            source.validate_primitive(primitive, slot.surface.base_color_uri.is_some())?;
            slot.counts.include(primitive)?;
            slot.push(
                PlacedPrimitive {
                    mesh,
                    primitive: primitive.index(),
                    transform,
                    fingerprint: source.primitive_fingerprint(primitive, transform)?,
                },
                &mut available_bytes,
            )
        })?;
        let mut slots: Vec<_> = materials.into_values().collect();
        require(!slots.is_empty(), "GLB scene contains no mesh primitives")?;
        slots.sort_unstable_by(|lhs, rhs| lhs.surface.slot.cmp(&rhs.surface.slot));
        if slots.len() > 1 {
            require(
                slots[0].surface.slot.is_some(),
                "every GLB material used by a multi-material scene requires extras.mundus.slot",
            )?;
            for neighbors in slots.windows(2) {
                if neighbors[0].surface.slot == neighbors[1].surface.slot {
                    let name = neighbors[0]
                        .surface
                        .slot
                        .as_deref()
                        .expect("named material");
                    return Err(invalid(format!("duplicate GLB material slot {name:?}")));
                }
            }
        }
        for slot in &mut slots {
            slot.finish();
        }
        Ok(Self {
            source,
            slots,
            available_bytes,
        })
    }

    pub(crate) fn surfaces(&self) -> impl Iterator<Item = &GlbSurface> {
        self.slots.iter().map(|slot| &slot.surface)
    }

    /// Import one triangle-list LOD for a physical material slot.
    pub(crate) fn import_slot(
        &self,
        slot: Option<&str>,
        id: &str,
        key: &str,
    ) -> io::Result<(MeshAsset, Vec<u8>)> {
        let index = self
            .slots
            .binary_search_by(|candidate| candidate.surface.slot.as_deref().cmp(&slot))
            .map_err(|_| invalid(format!("unknown GLB material slot {slot:?}")))?;
        let slot = &self.slots[index];
        let counts = &slot.counts;
        // Both the decoded geometry and its packed output are live while writing.
        require(
            counts.byte_len().saturating_mul(2) <= self.available_bytes,
            "decoded GLB geometry and packed output exceed available preparation memory",
        )?;
        let mut geometry = MeshGeometry {
            vertices: Vec::new(),
            tangents: Vec::new(),
            indices: Vec::new(),
            skin: None,
        };
        geometry
            .vertices
            .try_reserve_exact(counts.vertices as usize)
            .map_err(io::Error::other)?;
        geometry
            .indices
            .try_reserve_exact(counts.indices as usize)
            .map_err(io::Error::other)?;
        if counts.tangents == Some(true) {
            geometry
                .tangents
                .try_reserve_exact(counts.vertices as usize)
                .map_err(io::Error::other)?;
        }
        for placed in &slot.primitives {
            let primitive = self
                .source
                .document
                .meshes()
                .nth(placed.mesh)
                .and_then(|mesh| mesh.primitives().nth(placed.primitive))
                .expect("primitive indexed from this document");
            append_geometry(
                &mut geometry,
                &primitive,
                placed.transform,
                self.source.bin.as_ref(),
            )?;
        }
        debug_assert_eq!(geometry.vertices.len(), counts.vertices as usize);
        debug_assert_eq!(geometry.indices.len(), counts.indices as usize);
        let (bounds, _) = crate::mesh::geometry_bounds(&geometry).map_err(invalid)?;
        geometry.validate(&bounds).map_err(invalid)?;
        let asset = MeshAsset {
            id: id.into(),
            key: key.into(),
            bounds,
            lods: vec![MeshLod {
                vertices: counts.vertices,
                indices: counts.indices,
                error: 0.0,
            }],
            tangents: !geometry.tangents.is_empty(),
            skin: None,
        };
        asset.validate().map_err(invalid)?;
        let payload_len = asset
            .byte_len()
            .ok_or_else(|| invalid("GLB mesh byte extent overflows"))?;
        let mut payload = Vec::new();
        payload
            .try_reserve_exact(usize::try_from(payload_len).map_err(invalid)?)
            .map_err(io::Error::other)?;
        crate::mesh::write_geometry(&mut payload, &geometry)?;
        Ok((asset, payload))
    }
}

struct GlbSlot {
    surface: GlbSurface,
    primitives: Vec<PlacedPrimitive>,
    counts: GeometryCounts,
}

struct PlacedPrimitive {
    mesh: usize,
    primitive: usize,
    transform: Mat4,
    fingerprint: [u8; 32],
}

impl GlbSlot {
    fn push(&mut self, primitive: PlacedPrimitive, available_bytes: &mut u64) -> io::Result<()> {
        let capacity = self.primitives.capacity();
        if self.primitives.len() == capacity {
            let growth = capacity.max(4);
            let entry_bytes = std::mem::size_of::<PlacedPrimitive>() as u64;
            let new_allocation =
                (capacity.saturating_add(growth) as u64).saturating_mul(entry_bytes);
            require(
                new_allocation <= *available_bytes,
                "GLB primitive index exceeds available preparation memory",
            )?;
            self.primitives
                .try_reserve_exact(growth)
                .map_err(io::Error::other)?;
            let added = (self.primitives.capacity() - capacity) as u64 * entry_bytes;
            *available_bytes = available_bytes.checked_sub(added).ok_or_else(|| {
                invalid("GLB primitive index exceeds available preparation memory")
            })?;
        }
        self.primitives.push(primitive);
        Ok(())
    }

    fn finish(&mut self) {
        self.primitives
            .sort_unstable_by_key(|primitive| primitive.fingerprint);
        self.surface.geometry_fingerprint = match self.primitives.as_slice() {
            // The one-primitive product uses the established geometry receipt.
            [primitive] => primitive.fingerprint,
            primitives => {
                let mut hasher = blake3::Hasher::new();
                hasher.update(b"mundus-static-glb-slot-geometry-v1");
                for primitive in primitives {
                    hasher.update(&primitive.fingerprint);
                }
                *hasher.finalize().as_bytes()
            }
        };
    }
}

/// Decode a PNG and prepare the native tight mip chain for the declared role.
pub(crate) fn import_png(
    bytes: &[u8],
    id: &str,
    key: &str,
    format: TextureFormat,
    available_bytes: u64,
) -> io::Result<(TextureAsset, Vec<u8>)> {
    mundus_vfs::validate_key(key)?;
    require(
        key.ends_with(format.extension()),
        "PNG product key does not match the texture encoding",
    )?;
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(available_bytes);
    reader.limits(limits);
    let (width, height) = reader.into_dimensions().map_err(invalid)?;
    let layout = mundus_world::TextureLayout::with_format(width, height, format)
        .ok_or_else(|| invalid("invalid PNG texture dimensions"))?;
    let pixels = u64::from(width) * u64::from(height);
    // A PNG may decode to RGBA16 before conversion. Mip preparation holds the
    // RGBA8 working level, its successor (at most one half), and the output.
    let convert_bytes = pixels.saturating_mul(12);
    let mip_bytes = pixels.saturating_mul(6).saturating_add(layout.byte_len());
    require(
        convert_bytes.max(mip_bytes) <= available_bytes,
        "decoded PNG and mip output exceed available preparation memory",
    )?;
    let (image, decoded_layout) = crate::texture::decode_png_texture_with_limit(
        Cursor::new(bytes),
        format,
        Some(available_bytes),
    )?;
    debug_assert_eq!(layout, decoded_layout);
    let mut payload = Vec::new();
    payload
        .try_reserve_exact(usize::try_from(layout.byte_len()).map_err(invalid)?)
        .map_err(io::Error::other)?;
    crate::texture::write_mips(&mut payload, image, layout, format)?;
    Ok((
        TextureAsset {
            id: id.into(),
            format,
            key: key.into(),
            width,
            height,
        },
        payload,
    ))
}

#[derive(Default)]
struct GeometryCounts {
    vertices: u32,
    indices: u32,
    tangents: Option<bool>,
}

impl GeometryCounts {
    fn include(&mut self, primitive: &Primitive<'_>) -> io::Result<()> {
        let vertices = primitive
            .get(&Semantic::Positions)
            .expect("validated position accessor")
            .count();
        let indices = primitive
            .indices()
            .map_or(vertices, |accessor| accessor.count());
        self.vertices = self
            .vertices
            .checked_add(u32::try_from(vertices).map_err(invalid)?)
            .ok_or_else(|| invalid("GLB vertex count exceeds u32"))?;
        self.indices = self
            .indices
            .checked_add(u32::try_from(indices).map_err(invalid)?)
            .ok_or_else(|| invalid("GLB index count exceeds u32"))?;
        let tangents = primitive.get(&Semantic::Tangents).is_some();
        require(
            self.tangents.is_none_or(|value| value == tangents),
            "GLB primitives in the same slot must agree on tangent availability",
        )?;
        self.tangents = Some(tangents);
        Ok(())
    }

    fn byte_len(&self) -> u64 {
        let vertex_bytes = if self.tangents == Some(true) { 48 } else { 32 };
        u64::from(self.vertices) * vertex_bytes + u64::from(self.indices) * 4
    }
}

struct StaticGlb<'a> {
    document: Document,
    bin: Cow<'a, [u8]>,
}

impl<'a> StaticGlb<'a> {
    fn parse(bytes: &'a [u8], available_bytes: u64) -> io::Result<(Self, u64)> {
        require(
            bytes.len() >= 12 && bytes.starts_with(b"glTF"),
            "expected a GLB 2.0 file",
        )?;
        // Check before passing the declared length to the library's slice arithmetic.
        let declared_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        require(
            declared_len as usize == bytes.len(),
            "GLB length does not match the file",
        )?;
        let glb = gltf::binary::Glb::from_slice(bytes).map_err(invalid)?;
        let available_bytes = available_bytes
            .checked_sub(json_memory_charge(&glb.json))
            .ok_or_else(|| invalid("GLB metadata exceeds available preparation memory"))?;
        let document = gltf::Gltf::from_slice(&glb.json).map_err(invalid)?.document;
        require(
            document.as_json().asset.version == "2.0",
            "unsupported glTF asset version",
        )?;
        if let Some(extension) = document.extensions_used().next() {
            return Err(invalid(format!("unsupported GLB extension {extension}")));
        }
        require(
            document.animations().len() == 0 && document.skins().len() == 0,
            "static GLB requires a scene without animation or skinning",
        )?;
        let bin = glb
            .bin
            .ok_or_else(|| invalid("GLB has no embedded geometry buffer"))?;
        require(
            bytes.len() == 28 + glb.json.len() + bin.len(),
            "GLB has trailing bytes outside its JSON and BIN chunks",
        )?;
        let mut buffers = document.buffers();
        let buffer = buffers
            .next()
            .ok_or_else(|| invalid("GLB declares no geometry buffer"))?;
        require(
            matches!(buffer.source(), gltf::buffer::Source::Bin) && buffers.next().is_none(),
            "static GLB requires exactly one embedded geometry buffer",
        )?;
        require(
            bin.len()
                .checked_sub(buffer.length())
                .is_some_and(|padding| padding <= 3),
            "GLB BIN chunk does not match its declared buffer length",
        )?;
        Ok((Self { document, bin }, available_bytes))
    }

    fn visit_primitives(
        &self,
        mut visit: impl FnMut(usize, &Primitive<'_>, Mat4) -> io::Result<()>,
    ) -> io::Result<()> {
        let scene = self
            .document
            .default_scene()
            .or_else(|| {
                let mut scenes = self.document.scenes();
                (scenes.len() == 1).then(|| scenes.next()).flatten()
            })
            .ok_or_else(|| invalid("GLB requires a default scene or a single scene"))?;
        let mut nodes: Vec<_> = scene.nodes().map(|node| (node, Mat4::IDENTITY)).collect();
        nodes.reverse();
        let mut visited = vec![false; self.document.nodes().len()];
        while let Some((node, parent)) = nodes.pop() {
            require(
                !std::mem::replace(&mut visited[node.index()], true),
                "GLB scene nodes must form a tree or forest",
            )?;
            let source_transform = node.transform();
            if let Transform::Decomposed { rotation, .. } = source_transform {
                let rotation = Quat::from_array(rotation);
                require(
                    (rotation.length_squared() - 1.0).abs() <= 0.001,
                    "GLB node rotation must be a unit quaternion",
                )?;
            }
            let local = Mat4::from_cols_array_2d(&source_transform.matrix());
            require(
                local.is_finite() && local.row(3) == Vec4::W,
                "invalid GLB node transform",
            )?;
            let transform = parent * local;
            let children_start = nodes.len();
            nodes.extend(node.children().map(|child| (child, transform)));
            nodes[children_start..].reverse();
            if let Some(mesh) = node.mesh() {
                for primitive in mesh.primitives() {
                    visit(mesh.index(), &primitive, transform)?;
                }
            }
        }
        Ok(())
    }

    fn primitive_fingerprint(
        &self,
        primitive: &Primitive<'_>,
        transform: Mat4,
    ) -> io::Result<[u8; 32]> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"mundus-static-glb-geometry-v2");
        for value in transform.to_cols_array() {
            hasher.update(&value.to_le_bytes());
        }
        for (semantic, tag) in [
            (Semantic::Positions, 1),
            (Semantic::Normals, 2),
            (Semantic::TexCoords(0), 3),
            (Semantic::Tangents, 4),
        ] {
            self.hash_accessor(&mut hasher, tag, primitive.get(&semantic))?;
        }
        self.hash_accessor(&mut hasher, 5, primitive.indices())?;
        Ok(*hasher.finalize().as_bytes())
    }

    fn validate_primitive(&self, primitive: &Primitive<'_>, textured: bool) -> io::Result<()> {
        require(
            primitive.mode() == Mode::Triangles && primitive.morph_targets().len() == 0,
            "static GLB requires triangle lists without morph targets",
        )?;
        let positions = primitive
            .get(&Semantic::Positions)
            .ok_or_else(|| invalid("GLB primitive requires POSITION"))?;
        require(
            primitive.get(&Semantic::Normals).is_some(),
            "GLB primitive requires NORMAL",
        )?;
        require(
            !textured || primitive.get(&Semantic::TexCoords(0)).is_some(),
            "textured GLB primitive requires TEXCOORD_0",
        )?;
        for (semantic, accessor) in primitive.attributes() {
            let format = (
                accessor.data_type(),
                accessor.dimensions(),
                accessor.normalized(),
            );
            let supported = match semantic {
                Semantic::Positions | Semantic::Normals => {
                    format == (DataType::F32, Dimensions::Vec3, false)
                }
                Semantic::Tangents => format == (DataType::F32, Dimensions::Vec4, false),
                Semantic::TexCoords(0) => matches!(
                    format,
                    (DataType::F32, Dimensions::Vec2, false)
                        | (DataType::U8 | DataType::U16, Dimensions::Vec2, true)
                ),
                _ => false,
            };
            if !supported {
                return Err(invalid(format!(
                    "unsupported GLB vertex attribute {semantic:?} or accessor encoding"
                )));
            }
            require(
                positions.count() == accessor.count(),
                "GLB vertex attribute counts disagree",
            )?;
            self.accessor_span(&accessor)?;
        }
        let index_count = if let Some(indices) = primitive.indices() {
            require(
                matches!(
                    indices.data_type(),
                    DataType::U8 | DataType::U16 | DataType::U32
                ) && indices.dimensions() == Dimensions::Scalar
                    && !indices.normalized(),
                "invalid GLB index accessor encoding",
            )?;
            self.accessor_span(&indices)?;
            indices.count()
        } else {
            positions.count()
        };
        require(
            index_count >= 3 && index_count.is_multiple_of(3),
            "invalid GLB triangle count",
        )
    }

    fn accessor_span(&self, accessor: &Accessor<'_>) -> io::Result<(usize, &[u8])> {
        require(
            accessor.sparse().is_none(),
            "sparse GLB accessors are unsupported",
        )?;
        let view = accessor
            .view()
            .ok_or_else(|| invalid("GLB accessor requires a buffer view"))?;
        let size = accessor.size();
        let stride = view.stride().unwrap_or(size);
        require(
            stride >= size,
            "GLB accessor stride is smaller than its element",
        )?;
        let length = accessor
            .count()
            .checked_sub(1)
            .and_then(|last| last.checked_mul(stride))
            .and_then(|prefix| prefix.checked_add(size))
            .ok_or_else(|| invalid("invalid GLB accessor range"))?;
        let start = accessor.offset();
        let end = start
            .checked_add(length)
            .filter(|end| *end <= view.length())
            .ok_or_else(|| invalid("GLB accessor range exceeds its buffer view"))?;
        let view_end = view
            .offset()
            .checked_add(view.length())
            .filter(|end| *end <= view.buffer().length())
            .ok_or_else(|| invalid("GLB buffer view range exceeds the BIN buffer"))?;
        let buffer_view = &self.bin[view.offset()..view_end];
        Ok((stride, &buffer_view[start..end]))
    }

    fn hash_accessor(
        &self,
        hasher: &mut blake3::Hasher,
        tag: u8,
        accessor: Option<Accessor<'_>>,
    ) -> io::Result<()> {
        let Some(accessor) = accessor else {
            hasher.update(&[tag, 0]);
            return Ok(());
        };
        let (stride, bytes) = self.accessor_span(&accessor)?;
        hasher.update(&[tag, 1, accessor.normalized() as u8]);
        hasher.update(&accessor.data_type().as_gl_enum().to_le_bytes());
        hasher.update(&(accessor.count() as u64).to_le_bytes());
        let element_bytes = accessor.size();
        if stride == element_bytes {
            hasher.update(bytes);
        } else {
            // A buffer view may interleave multiple attributes. Hash the
            // elements this accessor consumes, independent of stride/padding.
            let mut buffer = [0; 4096];
            let mut filled = 0;
            for element in bytes.chunks(stride) {
                if filled + element_bytes > buffer.len() {
                    hasher.update(&buffer[..filled]);
                    filled = 0;
                }
                buffer[filled..filled + element_bytes].copy_from_slice(&element[..element_bytes]);
                filled += element_bytes;
            }
            hasher.update(&buffer[..filled]);
        }
        Ok(())
    }
}

fn json_memory_charge(json: &[u8]) -> u64 {
    // The parser owns the document even though the BIN data is borrowed.
    // Charge for collection capacity, decoded strings/scalars and records.
    // Counting structural bytes inside strings too keeps admission conservative.
    let containers = json
        .iter()
        .filter(|&&byte| matches!(byte, b'{' | b'['))
        .count() as u64;
    let record = std::mem::size_of::<gltf::json::Material>()
        .max(std::mem::size_of::<gltf::json::scene::Node>()) as u64;
    containers
        .saturating_mul(2 * record + 128)
        .saturating_add((json.len() as u64).saturating_mul(16))
}

fn inspect_material(material: &gltf::Material<'_>) -> io::Result<GlbSurface> {
    require(
        !material.double_sided()
            && material.normal_texture().is_none()
            && material.occlusion_texture().is_none()
            && material.emissive_texture().is_none()
            && material.emissive_factor() == [0.0; 3],
        "unsupported GLB material mode or texture channel",
    )?;
    let pbr = material.pbr_metallic_roughness();
    let metallic_roughness = [pbr.metallic_factor(), pbr.roughness_factor()];
    require(
        pbr.metallic_roughness_texture().is_none()
            && metallic_roughness
                .iter()
                .all(|factor| (0.0..=1.0).contains(factor)),
        "invalid GLB metallic/roughness factors or unsupported image channel",
    )?;
    let rgba = pbr.base_color_factor();
    require(
        rgba.iter().all(|value| (0.0..=1.0).contains(value)),
        "invalid GLB base color factor",
    )?;
    let alpha = match material.alpha_mode() {
        gltf::material::AlphaMode::Opaque => BaseAlpha::Opaque {},
        gltf::material::AlphaMode::Mask => {
            let cutoff = material.alpha_cutoff().unwrap_or(0.5);
            require((0.0..=1.0).contains(&cutoff), "invalid GLB mask cutoff")?;
            let cutoff = if cutoff == 0.0 { 0.0 } else { cutoff / rgba[3] };
            require(
                cutoff <= 1.0,
                "GLB alpha factor and mask cutoff cannot be represented together",
            )?;
            BaseAlpha::Mask { cutoff }
        }
        gltf::material::AlphaMode::Blend => BaseAlpha::Blend { opacity: rgba[3] },
    };
    let base_color_uri = pbr
        .base_color_texture()
        .map(external_base_color)
        .transpose()?;
    let mut slot = None;
    if let Some(extras) = material.extras() {
        let extras: serde_json::Value = serde_json::from_str(extras.get()).map_err(invalid)?;
        if let Some(value) = extras.get("mundus").and_then(|mundus| mundus.get("slot")) {
            let name = value
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| {
                    invalid("GLB material extras.mundus.slot must be a nonempty string")
                })?;
            slot = Some(name.to_owned());
        }
    }
    Ok(GlbSurface {
        slot,
        base_color_uri,
        color: [rgba[0], rgba[1], rgba[2]].map(linear_to_srgb),
        alpha,
        metallic_roughness,
        geometry_fingerprint: [0; 32],
    })
}

fn external_base_color(info: gltf::texture::Info<'_>) -> io::Result<String> {
    use gltf::texture::{MagFilter, MinFilter, WrappingMode};

    require(info.tex_coord() == 0, "GLB base color requires TEXCOORD_0")?;
    let texture = info.texture();
    let sampler = texture.sampler();
    require(
        sampler.wrap_s() == WrappingMode::ClampToEdge
            && sampler.wrap_t() == WrappingMode::ClampToEdge
            && matches!(sampler.mag_filter(), None | Some(MagFilter::Linear))
            && matches!(
                sampler.min_filter(),
                None | Some(MinFilter::LinearMipmapLinear)
            ),
        "GLB sampler is incompatible with the native linear clamp sampler",
    )?;
    match texture.source().source() {
        gltf::image::Source::Uri { uri, mime_type }
            if !uri.is_empty()
                && !uri.starts_with("data:")
                && matches!(mime_type, None | Some("image/png")) =>
        {
            Ok(uri.to_owned())
        }
        _ => Err(invalid("GLB base color requires an external PNG URI")),
    }
}

fn append_geometry(
    output: &mut MeshGeometry,
    primitive: &Primitive<'_>,
    transform: Mat4,
    bin: &[u8],
) -> io::Result<()> {
    let basis = Mat3::from_mat4(transform);
    let determinant = basis.determinant();
    require(
        transform.is_finite() && determinant.is_finite() && determinant != 0.0,
        "GLB mesh has a singular or non-finite transform",
    )?;
    let normal_basis = basis.inverse().transpose();
    let reader = primitive.reader(|_| Some(bin));
    let positions = reader
        .read_positions()
        .ok_or_else(|| invalid("unable to read GLB positions"))?;
    let normals = reader
        .read_normals()
        .ok_or_else(|| invalid("unable to read GLB normals"))?;
    let mut uvs = reader.read_tex_coords(0).map(|uvs| uvs.into_f32());
    let tangents = reader.read_tangents();
    let base = u32::try_from(output.vertices.len()).map_err(invalid)?;
    let count = u32::try_from(positions.len()).map_err(invalid)?;
    for (position, normal) in positions.zip(normals) {
        let normal = Vec3::from_array(normal);
        require(
            (normal.length() - 1.0).abs() <= 0.01,
            "GLB requires unit vertex normals",
        )?;
        let normal = normal_basis
            .mul_vec3(normal)
            .try_normalize()
            .ok_or_else(|| invalid("GLB transform produces a non-finite normal"))?;
        output.vertices.push(MeshVertex {
            position: transform
                .transform_point3(Vec3::from_array(position))
                .to_array(),
            normal: normal.to_array(),
            uv: uvs.as_mut().map_or([0.0; 2], |uvs| uvs.next().unwrap()),
        });
    }
    if let Some(tangents) = tangents {
        for (vertex, [x, y, z, w]) in output.vertices[base as usize..].iter().zip(tangents) {
            require(w.abs() == 1.0, "invalid GLB tangent handedness")?;
            let normal = Vec3::from_array(vertex.normal);
            let tangent = basis.mul_vec3(Vec3::new(x, y, z));
            let tangent = (tangent - normal * tangent.dot(normal))
                .try_normalize()
                .ok_or_else(|| invalid("invalid transformed GLB tangent"))?;
            output
                .tangents
                .push(tangent.extend(w * determinant.signum()).to_array());
        }
    }
    let index_start = output.indices.len();
    if let Some(indices) = reader.read_indices() {
        for index in indices.into_u32() {
            require(
                index < count,
                "GLB index is outside the primitive's vertex range",
            )?;
            output.indices.push(base + index);
        }
    } else {
        require(primitive.indices().is_none(), "unable to read GLB indices")?;
        output.indices.extend(base..base + count);
    }
    if determinant < 0.0 {
        for triangle in output.indices[index_start..].chunks_exact_mut(3) {
            triangle.swap(1, 2);
        }
    }
    Ok(())
}

fn linear_to_srgb(value: f32) -> f32 {
    if value == 1.0 {
        1.0
    } else if value <= 0.003_130_8 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

fn require(condition: bool, message: &'static str) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(invalid(message))
    }
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::fixture_glb;
