use std::{io, sync::Arc};

use mundus_vfs::{ResourceFingerprint, Vfs};

use super::{CoarseOpaqueShadow, ShadowLayout, ShadowRecipe};
use crate::{MeshAsset, MeshGeometry, WorldError, invalid, resource_io};

/// One admitted source for all static depth layouts of a single mesh.
/// Packed sources pin the mounted catalogs. Other stacks capture the complete
/// effective winner through one exact-length open. The owner fences installation
/// against the source actually consumed by its ordinary stock tier.
pub struct ShadowMeshSource {
    mesh: Arc<MeshAsset>,
    body: ResourceFingerprint,
    source: MeshBody,
}

enum MeshBody {
    Packed(Vfs),
    Captured(Vec<u8>),
}

#[derive(Clone, Copy)]
pub(super) enum TierSource<'a> {
    Packed(&'a Vfs),
    Captured(&'a [u8]),
}

impl ShadowMeshSource {
    /// Invoke on a worker with its retained-host and source-read grants in hand.
    /// A packed catalog lookup needs no payload grant. A loose capture owns up
    /// to max_capture_bytes for the lifetime of the handle.
    pub fn capture(
        vfs: &Vfs,
        mesh: Arc<MeshAsset>,
        max_capture_bytes: u64,
        current: impl Fn() -> bool,
    ) -> Result<Option<Self>, WorldError> {
        let check = || {
            if current() {
                Ok(())
            } else {
                Err(resource_io(
                    &mesh.key,
                    io::Error::new(
                        io::ErrorKind::Interrupted,
                        "shadow source capture was revoked",
                    ),
                ))
            }
        };
        check()?;
        if mesh.skin.is_some() {
            return Ok(None);
        }
        mesh.validate()?;
        let (source, body) = if vfs.is_packed_snapshot() {
            (MeshBody::Packed(vfs.clone()), packed_body(vfs, &mesh)?)
        } else {
            let len = mesh.byte_len().unwrap();
            if len > max_capture_bytes {
                return Err(WorldError::ReadGrant {
                    key: mesh.key.clone(),
                    required_bytes: len,
                    available_bytes: max_capture_bytes,
                });
            }
            let read = vfs
                .read_range_exact_measured(&mesh.key, 0..len, len)
                .map_err(|e| resource_io(&mesh.key, e))?;
            check()?;
            let digest = *blake3::hash(&read.bytes).as_bytes();
            (
                MeshBody::Captured(read.bytes),
                ResourceFingerprint { len, digest },
            )
        };
        check()?;
        Ok(Some(Self { mesh, body, source }))
    }

    pub fn recipe(&self, layout: ShadowLayout) -> ShadowRecipe<'_> {
        let source = match &self.source {
            MeshBody::Packed(vfs) => TierSource::Packed(vfs),
            MeshBody::Captured(bytes) => TierSource::Captured(bytes),
        };
        ShadowRecipe::from_body(source, &self.mesh, layout, self.body)
    }

    pub fn coarse_recipe(
        &self,
        layout: ShadowLayout,
    ) -> Result<Option<ShadowRecipe<'_>>, WorldError> {
        let MeshBody::Packed(vfs) = &self.source else {
            return Ok(None);
        };
        if layout.coarse_source_level(&self.mesh).is_none() {
            return Ok(None);
        }
        Ok(CoarseOpaqueShadow::read_optional(vfs)?
            .map(|coarse| self.recipe(layout).with_coarse(coarse)))
    }

    pub fn captured_bytes(&self) -> u64 {
        match &self.source {
            MeshBody::Captured(bytes) => bytes.len() as u64,
            MeshBody::Packed(_) => 0,
        }
    }

    pub fn fingerprint(&self) -> ResourceFingerprint {
        self.body
    }

    /// Compare to the BLAKE3 length and digest of the exact bytes consumed by
    /// the stock tier decoder. Packed sources can attest shared catalog identity
    /// instead. Includes every vertex attribute and the original indices.
    pub fn captured_tier_fingerprint(&self, level: usize) -> Option<ResourceFingerprint> {
        let MeshBody::Captured(bytes) = &self.source else {
            return None;
        };
        let range = self.mesh.range(level)?;
        let slice = &bytes[range.start as usize..range.end as usize];
        Some(ResourceFingerprint {
            len: slice.len() as u64,
            digest: *blake3::hash(slice).as_bytes(),
        })
    }
}

pub(super) fn packed_body(vfs: &Vfs, mesh: &MeshAsset) -> Result<ResourceFingerprint, WorldError> {
    let body = vfs
        .resource_fingerprint(&mesh.key, 0)
        .map_err(|e| resource_io(&mesh.key, e))?
        .fingerprint;
    if Some(body.len) != mesh.byte_len() {
        return Err(invalid(format!(
            "shadow source length differs for {}",
            mesh.key
        )));
    }
    Ok(body)
}

impl TierSource<'_> {
    pub(super) fn decode(
        self,
        mesh: &MeshAsset,
        level: usize,
        read_grant: u64,
    ) -> Result<(MeshGeometry, u64), WorldError> {
        let range = mesh
            .range(level)
            .ok_or_else(|| invalid("unknown shadow source tier"))?;
        match self {
            Self::Packed(vfs) => {
                let len = mesh.byte_len().unwrap();
                let bound = Vfs::range_read_bound(range.clone(), len).unwrap();
                if bound > read_grant {
                    return Err(WorldError::ReadGrant {
                        key: mesh.key.clone(),
                        required_bytes: bound,
                        available_bytes: read_grant,
                    });
                }
                let read = vfs
                    .read_range_exact_measured(&mesh.key, range, len)
                    .map_err(|e| resource_io(&mesh.key, e))?;
                Ok((
                    mesh.decode_lod(level, &read.bytes)?,
                    read.payload_bytes_read,
                ))
            }
            Self::Captured(bytes) => Ok((
                mesh.decode_lod(level, &bytes[range.start as usize..range.end as usize])?,
                0,
            )),
        }
    }
}
