//! Light-independent exact and generated depth streams for rigid mesh assets.
use std::{io, ops::Range};

use mundus_vfs::{ResourceFingerprint, Vfs};

use crate::{
    BaseAlpha, BaseGeometry, BaseObject, Bounds, MeshAsset, MeshGeometry, MeshLod, WorldError,
    invalid, resource_io,
};

const MAGIC: &[u8; 8] = b"MCAST002";
const PREFIX_BYTES: usize = 40;
const GENERATED_BYTES: usize = 12;

mod coarse;
mod source;
pub use coarse::{CoarseOpaqueShadow, CoarseOpaqueShadowPolicy};
pub use source::ShadowMeshSource;
use source::TierSource;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ShadowLayout {
    Position,
    PositionUv,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceRaster {
    Primitive,
    Deformed,
    Blended,
    MissingMask,
}

impl ShadowLayout {
    /// For an ordinary stock base. A caller with additional vertex deformation
    /// or a custom alpha shader must retain its own source raster.
    pub fn for_base(base: &BaseObject) -> Result<(&str, Self), SourceRaster> {
        let BaseGeometry::Mesh { mesh } = &base.geometry else {
            return Err(SourceRaster::Primitive);
        };
        match base.alpha {
            BaseAlpha::Opaque {} => Ok((mesh, Self::Position)),
            BaseAlpha::Mask { .. } if base.base_color_texture.is_some() => {
                Ok((mesh, Self::PositionUv))
            }
            BaseAlpha::Mask { .. } => Err(SourceRaster::MissingMask),
            BaseAlpha::Blend { .. } => Err(SourceRaster::Blended),
        }
    }

    pub fn stride(self) -> usize {
        match self {
            Self::Position => 12,
            Self::PositionUv => 20,
        }
    }

    pub fn can_generate(self, mesh: &MeshAsset) -> bool {
        self == Self::Position
            && mesh.skin.is_none()
            && matches!(mesh.lods.as_slice(), [base] if base.indices >= 6)
    }

    pub fn coarse_source_level(self, mesh: &MeshAsset) -> Option<usize> {
        (self == Self::Position
            && mesh.skin.is_none()
            && mesh.lods.len() > 1
            && mesh.lods.last()?.indices >= 6)
            .then(|| mesh.lods.len() - 1)
    }
}

/// Resolved from a validated descriptor and an immutable source for its exact bytes.
pub struct ShadowRecipe<'a> {
    source: TierSource<'a>,
    mesh: &'a MeshAsset,
    layout: ShadowLayout,
    digest: blake3::Hash,
    coarse: Option<CoarseOpaqueShadow>,
}

impl<'a> ShadowRecipe<'a> {
    pub fn resolve(
        vfs: &'a Vfs,
        mesh: &'a MeshAsset,
        layout: ShadowLayout,
    ) -> Result<Option<Self>, WorldError> {
        if mesh.skin.is_some() {
            return Ok(None);
        }
        if !vfs.is_packed_snapshot() {
            return Err(invalid(
                "shadow geometry needs an immutable effective source",
            ));
        }
        mesh.validate()?;
        let body = source::packed_body(vfs, mesh)?;
        Ok(Some(Self::from_body(
            TierSource::Packed(vfs),
            mesh,
            layout,
            body,
        )))
    }

    fn from_body(
        source: TierSource<'a>,
        mesh: &'a MeshAsset,
        layout: ShadowLayout,
        body: ResourceFingerprint,
    ) -> Self {
        let mut hash = blake3::Hasher::new_derive_key("mundus.shadow-geometry/rigid-v2");
        hash.update(&body.digest);
        hash.update(&[layout.stride() as u8, u8::from(mesh.tangents)]);
        for value in mesh.bounds.min.into_iter().chain(mesh.bounds.max) {
            hash.update(&value.to_le_bytes());
        }
        for lod in &mesh.lods {
            hash.update(&lod.vertices.to_le_bytes());
            hash.update(&lod.indices.to_le_bytes());
            hash.update(&lod.error.to_le_bytes());
        }
        Self {
            source,
            mesh,
            layout,
            digest: hash.finalize(),
            coarse: None,
        }
    }

    pub fn mesh(&self) -> &MeshAsset {
        self.mesh
    }
    pub fn matches_source(&self, source: &Vfs) -> bool {
        self.authored_products().is_some_and(|packed| {
            std::ptr::eq(packed, source) || packed.shares_packed_snapshot(source)
        })
    }
    /// Packed product overrides, available on an immutable authored stack.
    pub fn authored_products(&self) -> Option<&Vfs> {
        match self.source {
            TierSource::Packed(vfs) => Some(vfs),
            TierSource::Captured(_) => None,
        }
    }
    /// Decode the exact source tier and account for new VFS reads. Captured
    /// bytes already belong to the admitted source handle.
    pub fn decode_source_tier(
        &self,
        level: usize,
        read_grant: u64,
    ) -> Result<(MeshGeometry, u64), WorldError> {
        self.source.decode(self.mesh, level, read_grant)
    }
    pub fn layout(&self) -> ShadowLayout {
        self.layout
    }

    /// A separate recipe identity for a generated alternate of the exact
    /// coarsest authored stream. Its existing wire layout stays unchanged.
    pub fn with_coarse(mut self, coarse: CoarseOpaqueShadow) -> Self {
        if self.authored_products().is_some()
            && let Some(level) = self.layout.coarse_source_level(self.mesh)
        {
            let mut hash =
                blake3::Hasher::new_derive_key("mundus.shadow-geometry/coarse-opaque-v1");
            hash.update(self.digest.as_bytes());
            hash.update(&(level as u64).to_le_bytes());
            hash.update(&coarse.fingerprint.len.to_le_bytes());
            hash.update(&coarse.fingerprint.digest);
            self.digest = hash.finalize();
            self.coarse = Some(coarse);
        }
        self
    }

    pub fn coarse_policy(&self) -> Option<CoarseOpaqueShadowPolicy> {
        self.coarse.map(|coarse| coarse.policy)
    }

    pub fn generated_source_level(&self) -> Option<usize> {
        if self.coarse.is_some() {
            self.layout.coarse_source_level(self.mesh)
        } else {
            self.layout.can_generate(self.mesh).then_some(0)
        }
    }
    pub fn key(&self) -> String {
        format!("shadow-geometry/v2/{}.caster", self.digest.to_hex())
    }
    pub fn header_len(&self) -> usize {
        Self::header_len_for(self.mesh)
    }
    pub fn header_len_for(mesh: &MeshAsset) -> usize {
        PREFIX_BYTES + 4 * mesh.lods.len() + GENERATED_BYTES
    }

    /// Exact vertex counts are recorded after welding. A zeroed generated
    /// record records a completed recipe with no suitable alternate.
    pub fn header(
        &self,
        vertices: &[u32],
        generated: Option<GeneratedShadowTier>,
    ) -> Result<Vec<u8>, WorldError> {
        if vertices.len() != self.mesh.lods.len() {
            return Err(invalid("invalid shadow tier count"));
        }
        let mut header = Vec::with_capacity(self.header_len());
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(self.digest.as_bytes());
        for (&count, source) in vertices.iter().zip(&self.mesh.lods) {
            check_count(count, source)?;
            header.extend_from_slice(&count.to_le_bytes());
        }
        if let Some(tier) = generated {
            self.check_generated(tier)?;
            header.extend_from_slice(&tier.vertices.to_le_bytes());
            header.extend_from_slice(&tier.indices.to_le_bytes());
            header.extend_from_slice(&tier.surface_error.to_le_bytes());
        } else {
            header.extend_from_slice(&[0; GENERATED_BYTES]);
        }
        Ok(header)
    }

    fn check_generated(&self, tier: GeneratedShadowTier) -> Result<(), WorldError> {
        let source = self
            .generated_source_level()
            .map(|level| &self.mesh.lods[level])
            .ok_or_else(|| invalid("shadow recipe does not permit an alternate"))?;
        if tier.indices == 0
            || !tier.indices.is_multiple_of(3)
            || tier.indices >= source.indices
            || tier.vertices == 0
            || tier.vertices > source.vertices.min(tier.indices)
            || !tier.surface_error.is_finite()
            || tier.surface_error < 0.
        {
            return Err(invalid("invalid generated shadow tier"));
        }
        Ok(())
    }

    /// An absent key is a normal miss. Malformed or unreadable candidates return an error.
    pub fn lookup(
        &self,
        store: &Vfs,
        read_grant: u64,
    ) -> Result<Option<ShadowProduct>, WorldError> {
        if !store.is_packed_snapshot() {
            return Err(invalid("shadow products need an immutable packed snapshot"));
        }
        let key = self.key();
        let fingerprint = match store.resource_fingerprint(&key, 0) {
            Ok(found) => found.fingerprint,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(resource_io(&key, e)),
        };
        let len = fingerprint.len;
        let mut offset = self.header_len() as u64;
        let header = read_range(store, &key, len, 0..offset, read_grant)?;
        if &header[..8] != MAGIC || &header[8..PREFIX_BYTES] != self.digest.as_bytes() {
            return Err(invalid(
                "shadow product has an incompatible version or source recipe",
            ));
        }
        let mut tiers = Vec::with_capacity(self.mesh.lods.len());
        let (exact, candidate) = header[PREFIX_BYTES..].split_at(self.mesh.lods.len() * 4);
        for (chunk, source) in exact.chunks_exact(4).zip(&self.mesh.lods) {
            let vertices = u32::from_le_bytes(chunk.try_into().unwrap());
            check_count(vertices, source)?;
            let vertex_bytes = u64::from(vertices) * self.layout.stride() as u64;
            let end = offset
                .checked_add(vertex_bytes + u64::from(source.indices) * 4)
                .ok_or_else(|| invalid("shadow product layout overflow"))?;
            tiers.push(ShadowTier {
                vertices,
                indices: source.indices,
                error: source.error,
                bytes: offset..end,
            });
            offset = end;
        }
        let generated = if candidate == [0; GENERATED_BYTES] {
            None
        } else {
            let word = |i| <[u8; 4]>::try_from(&candidate[i..i + 4]).unwrap();
            let tier = GeneratedShadowTier {
                vertices: u32::from_le_bytes(word(0)),
                indices: u32::from_le_bytes(word(4)),
                surface_error: f32::from_le_bytes(word(8)),
            };
            self.check_generated(tier)?;
            let end = offset
                .checked_add(
                    u64::from(tier.vertices) * self.layout.stride() as u64
                        + u64::from(tier.indices) * 4,
                )
                .ok_or_else(|| invalid("generated shadow product layout overflow"))?;
            let bytes = offset..end;
            offset = end;
            Some((tier, bytes))
        };
        if offset != len {
            return Err(invalid(
                "shadow product length differs from its tier layout",
            ));
        }
        Ok(Some(ShadowProduct {
            key,
            store: store.clone(),
            layout: self.layout,
            bounds: self.mesh.bounds,
            fingerprint,
            tiers,
            generated,
            generated_source_level: self.generated_source_level(),
            min_directional_texel_meters: self
                .coarse_policy()
                .map(|policy| policy.min_texel_meters),
        }))
    }
}

fn check_count(count: u32, source: &MeshLod) -> Result<(), WorldError> {
    if count == 0 || count > source.vertices.min(source.indices) {
        return Err(invalid("invalid compact shadow vertex count"));
    }
    Ok(())
}

fn read_range(
    vfs: &Vfs,
    key: &str,
    len: u64,
    range: Range<u64>,
    grant: u64,
) -> Result<Vec<u8>, WorldError> {
    let bound = Vfs::range_read_bound(range.clone(), len)
        .ok_or_else(|| invalid("invalid shadow product range"))?;
    if bound > grant {
        return Err(WorldError::ReadGrant {
            key: key.into(),
            required_bytes: bound,
            available_bytes: grant,
        });
    }
    Ok(vfs
        .read_range_exact_measured(key, range, len)
        .map_err(|e| resource_io(key, e))?
        .bytes)
}

pub struct ShadowProduct {
    key: String,
    store: Vfs,
    layout: ShadowLayout,
    bounds: Bounds,
    fingerprint: ResourceFingerprint,
    tiers: Vec<ShadowTier>,
    generated: Option<(GeneratedShadowTier, Range<u64>)>,
    generated_source_level: Option<usize>,
    min_directional_texel_meters: Option<f32>,
}

#[derive(Clone, Debug)]
pub struct ShadowTier {
    pub vertices: u32,
    pub indices: u32,
    pub error: f32,
    pub bytes: Range<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeneratedShadowTier {
    pub vertices: u32,
    pub indices: u32,
    /// Certified two-way surface displacement bound in local metres.
    pub surface_error: f32,
}

impl ShadowProduct {
    pub fn header_read_bound(&self) -> u64 {
        Vfs::range_read_bound(0..self.tiers[0].bytes.start, self.fingerprint.len).unwrap()
    }
    pub fn key(&self) -> &str {
        &self.key
    }
    /// Fingerprint of the winning immutable VFS payload, including authored overrides.
    pub fn fingerprint(&self) -> ResourceFingerprint {
        self.fingerprint
    }
    pub fn layout(&self) -> ShadowLayout {
        self.layout
    }
    pub fn tiers(&self) -> &[ShadowTier] {
        &self.tiers
    }
    pub fn read_bound(&self, level: usize) -> Option<u64> {
        Vfs::range_read_bound(self.tiers.get(level)?.bytes.clone(), self.fingerprint.len)
    }

    pub fn generated_tier(&self) -> Option<&GeneratedShadowTier> {
        self.generated.as_ref().map(|(tier, _)| tier)
    }

    pub fn generated_source_level(&self) -> Option<usize> {
        self.generated_source_level
    }

    pub fn min_directional_texel_meters(&self) -> Option<f32> {
        self.min_directional_texel_meters
    }

    pub fn generated_read_bound(&self) -> Option<u64> {
        let (_, bytes) = self.generated.as_ref()?;
        Vfs::range_read_bound(bytes.clone(), self.fingerprint.len)
    }

    pub fn read_generated(&self, read_grant: u64) -> Result<Vec<u8>, WorldError> {
        let (tier, bytes) = self
            .generated
            .as_ref()
            .ok_or_else(|| invalid("missing generated shadow tier"))?;
        self.read_stream(tier.vertices, bytes.clone(), read_grant)
    }

    /// Validated interleaved little-endian vertices followed by little-endian u32 triangles.
    pub fn read_tier(&self, level: usize, read_grant: u64) -> Result<Vec<u8>, WorldError> {
        let tier = self
            .tiers
            .get(level)
            .ok_or_else(|| invalid("unknown shadow tier"))?;
        self.read_stream(tier.vertices, tier.bytes.clone(), read_grant)
    }

    fn read_stream(
        &self,
        vertex_count: u32,
        range: Range<u64>,
        read_grant: u64,
    ) -> Result<Vec<u8>, WorldError> {
        let bytes = read_range(
            &self.store,
            &self.key,
            self.fingerprint.len,
            range,
            read_grant,
        )?;
        let stride = self.layout.stride();
        let (vertices, indices) = bytes.split_at(vertex_count as usize * stride);
        for vertex in vertices.chunks_exact(stride) {
            let float = |i: usize| f32::from_le_bytes(vertex[i..i + 4].try_into().unwrap());
            if !self.bounds.contains([float(0), float(4), float(8)])
                || (self.layout == ShadowLayout::PositionUv
                    && !(float(12).is_finite() && float(16).is_finite()))
            {
                return Err(invalid("invalid shadow vertex"));
            }
        }
        for index in indices.chunks_exact(4) {
            if u32::from_le_bytes(index.try_into().unwrap()) >= vertex_count {
                return Err(invalid("invalid shadow vertex index"));
            }
        }
        Ok(bytes)
    }
}
