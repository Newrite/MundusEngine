use bevy::{
    pbr::PreparedMaterial,
    prelude::*,
    render::{
        erased_render_asset::ErasedRenderAssets,
        material_bind_groups::MaterialBindGroupAllocators,
        render_resource::{SamplerId, TextureViewId},
        texture::GpuImage,
    },
};
use std::any::TypeId;

/// Returns physical identities only when the current raster material actually
/// samples this image with its current view and sampler.
pub(super) fn prepared_pair(
    material: AssetId<StandardMaterial>,
    image: &GpuImage,
    materials: &ErasedRenderAssets<PreparedMaterial>,
    allocators: &MaterialBindGroupAllocators,
) -> Option<(TextureViewId, SamplerId)> {
    let prepared = materials.get(material.untyped())?;
    let pair = allocators
        .get(&TypeId::of::<StandardMaterial>())?
        .sampled_texture_2d(prepared.binding, 1, 2)?;
    (pair == (image.texture_view.id(), image.sampler.id())).then_some(pair)
}
