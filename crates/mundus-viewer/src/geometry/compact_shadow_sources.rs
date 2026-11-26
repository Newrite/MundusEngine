//! Exact source authority for compact products consumed by stock shadow draws.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use bevy::prelude::{AssetId, Mesh};
use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::{MeshAsset, WorldError, shadow_geometry::ShadowMeshSource};

use super::{MeshStream, Reservation, Tier};

#[derive(Clone, Copy)]
pub(super) enum StockBytes {
    PinnedCatalog,
    Captured(ResourceFingerprint),
}

impl StockBytes {
    pub(super) fn from_read(vfs: &Vfs, bytes: &[u8]) -> Self {
        if vfs.is_packed_snapshot() {
            Self::PinnedCatalog
        } else {
            Self::Captured(ResourceFingerprint {
                len: bytes.len() as u64,
                digest: *blake3::hash(bytes).as_bytes(),
            })
        }
    }
}

#[derive(Clone)]
pub(super) struct StockTier {
    tier: Tier,
    generation: u64,
    stock: StockBytes,
    current: Arc<AtomicBool>,
}

pub(crate) struct ShadowMeshTicket {
    source: StockTier,
    pub(crate) asset: Arc<MeshAsset>,
    vfs: Arc<Vfs>,
    pub(crate) far_vegetation: bool,
}

impl ShadowMeshTicket {
    pub(crate) fn generation(&self) -> u64 {
        self.source.generation
    }

    pub(crate) fn level(&self) -> usize {
        self.source.tier.level
    }

    pub(crate) fn current(&self) -> bool {
        self.source.current.load(Ordering::Acquire)
    }

    pub(crate) fn capture_bytes(&self) -> u64 {
        if self.vfs.is_packed_snapshot() {
            0
        } else {
            self.asset.byte_len().expect("validated stock mesh")
        }
    }

    pub(crate) fn capture(&self) -> Result<Option<ShadowMeshSource>, WorldError> {
        let source = ShadowMeshSource::capture(
            &self.vfs,
            self.asset.clone(),
            self.capture_bytes(),
            self.far_vegetation,
            || self.current(),
        )?;
        Ok(source.filter(|source| {
            self.current()
                && match self.source.stock {
                    StockBytes::PinnedCatalog => self.vfs.is_packed_snapshot(),
                    StockBytes::Captured(expected) => {
                        source.captured_tier_fingerprint(self.level()) == Some(expected)
                    }
                }
        }))
    }
}

impl MeshStream {
    pub(crate) fn enable_compact_shadow_sources(&mut self) {
        self.compact_shadow_sources.get_or_insert_default();
    }

    pub(crate) fn compact_shadow_source_generation(&self, id: AssetId<Mesh>) -> Option<u64> {
        self.compact_shadow_sources
            .as_ref()?
            .get(&id)
            .map(|source| source.generation)
    }

    pub(crate) fn caster_asset(&self, id: AssetId<Mesh>) -> Option<(&MeshAsset, usize)> {
        let tier = self.compact_shadow_sources.as_ref()?.get(&id)?.tier;
        Some((self.index.meshes.get(tier.slot)?, tier.level))
    }

    pub(crate) fn is_far_vegetation_caster(&self, id: AssetId<Mesh>) -> bool {
        self.compact_shadow_sources
            .as_ref()
            .and_then(|sources| sources.get(&id))
            .is_some_and(|source| self.has_far_vegetation_caster(source.tier.slot))
    }

    pub(crate) fn compact_shadow_ticket(&self, id: AssetId<Mesh>) -> Option<ShadowMeshTicket> {
        let source = self.compact_shadow_sources.as_ref()?.get(&id)?.clone();
        Some(ShadowMeshTicket {
            asset: Arc::new(self.index.meshes.get(source.tier.slot)?.clone()),
            vfs: self.vfs.clone(),
            far_vegetation: self.has_far_vegetation_caster(source.tier.slot),
            source,
        })
    }

    pub(super) fn record_compact_shadow_source(
        &mut self,
        id: AssetId<Mesh>,
        allocation: Reservation,
        stock: StockBytes,
    ) {
        if let Some(sources) = &mut self.compact_shadow_sources {
            let old = sources.insert(
                id,
                StockTier {
                    tier: allocation.tier,
                    generation: allocation.generation,
                    stock,
                    current: Arc::new(AtomicBool::new(true)),
                },
            );
            debug_assert!(old.is_none(), "one decoded source per mesh handle");
            if let Some(old) = old {
                old.current.store(false, Ordering::Release);
            }
        }
    }

    pub(super) fn revoke_compact_shadow_source(&mut self, id: AssetId<Mesh>) {
        if let Some(source) = self
            .compact_shadow_sources
            .as_mut()
            .and_then(|sources| sources.remove(&id))
        {
            source.current.store(false, Ordering::Release);
        }
    }
}
