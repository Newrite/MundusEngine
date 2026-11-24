//! The streaming owner's physical image recipe and readiness check.
use bevy::{
    asset::{AssetId, RenderAssetUsages},
    prelude::Image,
    render::{
        render_resource::{
            DefaultImageSampler, DefaultImageSamplerDescriptor, Extent3d, SamplerId,
            TextureDimension, TextureFormat, TextureId, TextureUsages, TextureViewId,
        },
        texture::GpuImage,
    },
};
use mundus_world::{MipTail, TextureFormat as WorldTextureFormat};

/// The stream's acknowledged allocation and the exact bytes used to create it.
#[derive(Clone, Debug)]
pub(crate) struct ResidentShadowTail {
    pub slot: usize,
    pub image: AssetId<Image>,
    pub texture: TextureId,
    pub base_mip: u32,
    pub tail: MipTail,
    pub digest: blake3::Hash,
}

impl ResidentShadowTail {
    /// Only the full allocation view and matching default trilinear sampler are
    /// supported by the first packed mask comparison.
    pub(crate) fn bound_sampler(
        &self,
        image: &GpuImage,
        pair: (TextureViewId, SamplerId),
        default_sampler: &DefaultImageSampler,
        descriptor: &DefaultImageSamplerDescriptor,
    ) -> Option<wgpu::SamplerDescriptor<'static>> {
        if self.texture != image.texture.id()
            || pair != (image.texture_view.id(), image.sampler.id())
            || image.sampler.id() != default_sampler.id()
            || !matches_tail(image, &self.tail)
        {
            return None;
        }
        let mut sampler = descriptor.as_wgpu();
        sampler.label = None;
        let supported = wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        };
        (sampler == supported).then_some(supported)
    }
}

fn gpu_format(tail: &MipTail) -> TextureFormat {
    match tail.format {
        WorldTextureFormat::BaseColorSrgb => TextureFormat::Rgba8UnormSrgb,
        WorldTextureFormat::NormalXy => TextureFormat::Rg8Unorm,
        WorldTextureFormat::MetallicRoughness => TextureFormat::Rgba8Unorm,
    }
}

pub(super) fn image_from_tail(tail: &MipTail, data: Vec<u8>) -> Image {
    let mut image = Image::new_uninit(
        Extent3d {
            width: tail.width,
            height: tail.height,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        gpu_format(tail),
        RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_descriptor.mip_level_count = tail.mip_count;
    // WGPU adds COPY_DST for the initial upload. Keeping it out of the image
    // descriptor makes Bevy allocate a new texture on a later data upload,
    // so a reused ID cannot certify bytes from an earlier tail.
    image
        .texture_descriptor
        .usage
        .remove(TextureUsages::COPY_DST);
    image.data = Some(data);
    image
}

pub(super) fn matches_tail(image: &GpuImage, tail: &MipTail) -> bool {
    let texture = &image.texture;
    image.had_data
        && image.texture_view_descriptor.is_none()
        && !image
            .texture_descriptor
            .usage
            .contains(TextureUsages::COPY_DST)
        && texture.dimension() == TextureDimension::D2
        && texture.depth_or_array_layers() == 1
        && texture.sample_count() == 1
        && texture.width() == tail.width
        && texture.height() == tail.height
        && texture.mip_level_count() == tail.mip_count
        && texture.format() == gpu_format(tail)
}
