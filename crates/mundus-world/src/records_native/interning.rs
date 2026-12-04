use std::{
    collections::HashMap,
    hash::{BuildHasher, Hash, Hasher},
    sync::{Arc, Mutex, Weak},
};

use mundus_vfs::ResourceFingerprint;
use serde::{Deserialize, Serialize};

use super::inputs::MaterialInput;
use crate::{BaseAlpha, LodMaterial};

/// Version of the checked local texture backing, independent of RecordKey.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct TextureVersion {
    pub len: u64,
    pub digest: [u8; 32],
}

impl From<ResourceFingerprint> for TextureVersion {
    fn from(fingerprint: ResourceFingerprint) -> Self {
        Self {
            len: fingerprint.len,
            digest: fingerprint.digest,
        }
    }
}

/// An immutable surface recipe for the native PBR representation.
#[derive(Debug, PartialEq)]
pub struct PreparedMaterial {
    pub(super) texture_slots: [Option<u32>; 3],
    pub(super) surface: LodMaterial,
    pub(super) textures: [Option<TextureVersion>; 3],
}

impl PreparedMaterial {
    pub fn surface(&self) -> &LodMaterial {
        &self.surface
    }

    pub(super) fn input(&self) -> MaterialInput {
        MaterialInput {
            color: self.surface.color,
            alpha: self.surface.alpha,
            textures: self.texture_slots,
        }
    }

    fn normalize(&mut self) {
        fn positive_zero(value: f32) -> f32 {
            if value == 0.0 { 0.0 } else { value }
        }
        self.surface.color = self.surface.color.map(positive_zero);
        match &mut self.surface.alpha {
            BaseAlpha::Mask { cutoff } => *cutoff = positive_zero(*cutoff),
            BaseAlpha::Blend { opacity } => *opacity = positive_zero(*opacity),
            BaseAlpha::Opaque {} => {}
        }
    }

    fn hash(&self, mut hasher: impl Hasher) -> u64 {
        self.surface.color.map(f32::to_bits).hash(&mut hasher);
        std::mem::discriminant(&self.surface.alpha).hash(&mut hasher);
        match self.surface.alpha {
            BaseAlpha::Mask { cutoff } => cutoff.to_bits().hash(&mut hasher),
            BaseAlpha::Blend { opacity } => opacity.to_bits().hash(&mut hasher),
            BaseAlpha::Opaque {} => {}
        }
        self.surface.base_color_texture.hash(&mut hasher);
        self.surface.normal_texture.hash(&mut hasher);
        self.surface.metallic_roughness_texture.hash(&mut hasher);
        self.texture_slots.hash(&mut hasher);
        self.textures.hash(&mut hasher);
        hasher.finish()
    }
}

/// The current table and in-flight readers own recipes. The weak index can
/// find a still-live recipe from an older table without extending its life.
#[derive(Debug, Default)]
pub(super) struct MaterialInterner {
    by_hash: Mutex<HashMap<u64, Vec<Weak<PreparedMaterial>>>>,
}

impl MaterialInterner {
    pub(super) fn prune(&self) {
        self.by_hash
            .lock()
            .expect("surface recipe index lock")
            .retain(|_, candidates| {
                candidates.retain(|candidate| candidate.strong_count() > 0);
                !candidates.is_empty()
            });
    }

    pub(super) fn intern(&self, mut recipe: PreparedMaterial) -> Arc<PreparedMaterial> {
        recipe.normalize();
        let mut by_hash = self.by_hash.lock().expect("surface recipe index lock");
        let hash = recipe.hash(by_hash.hasher().build_hasher());
        let candidates = by_hash.entry(hash).or_default();
        if let Some(shared) = candidates
            .iter()
            .filter_map(Weak::upgrade)
            .find(|candidate| **candidate == recipe)
        {
            return shared;
        }
        let shared = Arc::new(recipe);
        candidates.push(Arc::downgrade(&shared));
        shared
    }
}
