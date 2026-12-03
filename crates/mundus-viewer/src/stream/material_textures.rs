use std::num::NonZeroUsize;

use bevy::prelude::*;
use mundus_vfs::ResourceFingerprint;
use mundus_world::{
    BaseMaterial, BaseObject, TextureAsset, TextureFormat, hlod::node_packet::NodePacketBucket,
};

use crate::ModelSlots;

/// The authored color, normal and metallic/roughness inputs to one draw.
/// Slot numbers address the same allocations across all views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct MaterialTextures([Option<NonZeroUsize>; 3]);

impl MaterialTextures {
    const ROLES: [TextureFormat; 3] = [
        TextureFormat::BaseColorSrgb,
        TextureFormat::NormalXy,
        TextureFormat::MetallicRoughness,
    ];

    pub(crate) fn new(slots: [Option<usize>; 3]) -> Self {
        Self(slots.map(|slot| {
            slot.map(|slot| NonZeroUsize::new(slot + 1).expect("slot indexes a texture array"))
        }))
    }

    pub(crate) fn for_base(base: &BaseObject, slots: &ModelSlots) -> Self {
        Self::for_material(base.material_at(0), slots)
    }

    pub(crate) fn for_material(material: BaseMaterial<'_>, slots: &ModelSlots) -> Self {
        Self::new(
            [
                material.base_color_texture,
                material.normal_texture,
                material.metallic_roughness_texture,
            ]
            .map(|asset| asset.map(|id| slots.textures[id])),
        )
    }

    pub(crate) fn for_bucket(bucket: &NodePacketBucket, slots: &ModelSlots) -> Option<Self> {
        let lookup = |texture: &Option<(TextureAsset, ResourceFingerprint)>| match texture {
            Some((asset, _)) => Some(Some(*slots.textures.get(&asset.id)?)),
            None => Some(None),
        };
        Some(Self::new([
            lookup(&bucket.texture)?,
            lookup(&bucket.normal)?,
            lookup(&bucket.metallic_roughness)?,
        ]))
    }

    #[cfg(test)]
    pub(super) fn only_base_color(slot: Option<usize>) -> Self {
        Self::new([slot, None, None])
    }

    pub(crate) fn base_color(self) -> Option<usize> {
        Self::slot(self.0[0])
    }

    pub(super) fn has_normal(self) -> bool {
        self.0[1].is_some()
    }

    pub(super) fn is_empty(self) -> bool {
        self.0.iter().all(Option::is_none)
    }

    pub(crate) fn iter(self) -> impl Iterator<Item = (TextureFormat, usize)> {
        Self::ROLES
            .into_iter()
            .zip(self.0)
            .filter_map(|(role, slot)| Some((role, Self::slot(slot)?)))
    }

    pub(super) fn versions(self, mut version: impl FnMut(usize) -> u64) -> [u64; 3] {
        self.0.map(|slot| Self::slot(slot).map_or(0, &mut version))
    }

    fn slot(slot: Option<NonZeroUsize>) -> Option<usize> {
        slot.map(|slot| slot.get() - 1)
    }
}

pub(crate) fn material_image(
    material: &StandardMaterial,
    role: TextureFormat,
) -> Option<&Handle<Image>> {
    match role {
        TextureFormat::BaseColorSrgb => material.base_color_texture.as_ref(),
        TextureFormat::NormalXy => material.normal_map_texture.as_ref(),
        TextureFormat::MetallicRoughness => material.metallic_roughness_texture.as_ref(),
    }
}

pub(crate) fn bind_material_image(
    material: &mut StandardMaterial,
    role: TextureFormat,
    image: Option<Handle<Image>>,
) {
    match role {
        TextureFormat::BaseColorSrgb => {
            material.base_color_texture = Some(image.unwrap_or_default())
        }
        TextureFormat::NormalXy => material.normal_map_texture = image,
        TextureFormat::MetallicRoughness => {
            let (metallic, roughness) = if image.is_some() {
                (1.0, 1.0)
            } else {
                (0.0, 0.85)
            };
            material.metallic_roughness_texture = image;
            material.metallic = metallic;
            material.perceptual_roughness = roughness;
        }
    }
}
