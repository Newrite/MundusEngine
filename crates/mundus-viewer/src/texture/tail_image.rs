use bevy::{
    asset::RenderAssetUsages,
    prelude::Image,
    render::render_resource::{Extent3d, TextureDimension, TextureFormat},
};
use mundus_world::MipTail;

pub(crate) fn image_from_tail(tail: MipTail, data: Vec<u8>) -> Image {
    let mut image = Image::new_uninit(
        Extent3d {
            width: tail.width,
            height: tail.height,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_descriptor.mip_level_count = tail.mip_count;
    image.data = Some(data);
    image
}
