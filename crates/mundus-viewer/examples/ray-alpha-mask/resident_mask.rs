use bevy::{
    asset::AssetId,
    image::Image,
    render::{render_asset::RenderAssets, texture::GpuImage},
};

/// A physical render asset and the residency revision for which it was published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MaskVersion {
    pub image: AssetId<Image>,
    pub revision: u64,
}

pub(super) struct MaskBinding<'a> {
    pub requested: MaskVersion,
    pub bound: MaskVersion,
    pub image: &'a GpuImage,
}

impl<'a> MaskBinding<'a> {
    pub fn resolve(
        images: &'a RenderAssets<GpuImage>,
        requested: MaskVersion,
        bound: MaskVersion,
    ) -> Option<Self> {
        Some(Self {
            requested,
            bound,
            image: images.get(bound.image)?,
        })
    }

    pub fn is_current(&self) -> bool {
        self.requested == self.bound
    }
}
