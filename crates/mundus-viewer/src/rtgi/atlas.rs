use super::{Job, view::Published};
use bevy::{
    asset::RenderAssetUsages,
    image::ImageSampler,
    prelude::*,
    render::{
        render_asset::RenderAssets,
        render_resource::{TextureId, TextureViewId},
        renderer::RenderDevice,
        texture::GpuImage,
    },
};
use std::{collections::HashMap, num::NonZeroU32};

fn extent([x, y, z]: [u32; 3]) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: x,
        height: y * 2,
        depth_or_array_layers: z * 3,
    }
}

pub(super) fn image(grid: [u32; 3]) -> Image {
    let mut image = Image::new_uninit(
        extent(grid),
        wgpu::TextureDimension::D3,
        wgpu::TextureFormat::Rgba16Float,
        RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_descriptor.label = Some("mundus.lighting/gi/irradiance_atlas");
    image.texture_descriptor.usage |= wgpu::TextureUsages::STORAGE_BINDING;
    image.sampler = ImageSampler::linear();
    image
}

pub(super) enum Zero {
    ClearTexture,
    Storage(super::retire::AtlasFill),
}
impl Zero {
    pub fn new(device: &RenderDevice) -> Self {
        if device.features().contains(wgpu::Features::CLEAR_TEXTURE) {
            Self::ClearTexture
        } else {
            Self::Storage(super::retire::AtlasFill::new(device, "initialize"))
        }
    }
    pub fn encode(
        &self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        view: &wgpu::TextureView,
    ) -> &'static str {
        match self {
            Self::ClearTexture => {
                encoder.clear_texture(texture, &wgpu::ImageSubresourceRange::default());
                "clear_texture"
            }
            Self::Storage(pipe) => {
                let group = pipe.bind(device, view);
                pipe.encode(encoder, &group, texture.size());
                "storage_zero"
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Physical {
    pub texture: TextureId,
    pub view: TextureViewId,
    pub bytes: u64,
}
impl Physical {
    fn from_image(gpu: &GpuImage) -> Self {
        let t = &gpu.texture;
        let size = t.size();
        Self {
            texture: t.id(),
            view: gpu.texture_view.id(),
            bytes: u64::from(size.width)
                * u64::from(size.height)
                * u64::from(size.depth_or_array_layers)
                * 8,
        }
    }
    pub fn checked(gpu: &GpuImage, grid: [u32; 3]) -> Option<Self> {
        let t = &gpu.texture;
        (t.format() == wgpu::TextureFormat::Rgba16Float
            && t.dimension() == wgpu::TextureDimension::D3
            && t.size() == extent(grid)
            && t.mip_level_count() == 1
            && t.sample_count() == 1
            && t.usage().contains(
                wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
            ))
        .then(|| Self::from_image(gpu))
    }
    pub fn receipt(self, job: u64) -> super::timing::AtlasAllocation {
        super::timing::AtlasAllocation {
            job,
            texture: NonZeroU32::from(self.texture).get(),
            view: NonZeroU32::from(self.view).get(),
            bytes: self.bytes,
        }
    }
    pub fn same_binding(&self, texture: TextureId, view: TextureViewId) -> bool {
        self.texture == texture && self.view == view
    }
    pub fn matches(&self, image: Option<&GpuImage>) -> bool {
        image.is_some_and(|i| self.same_binding(i.texture.id(), i.texture_view.id()))
    }
    #[cfg(test)]
    pub fn test_value() -> Self {
        Self {
            texture: TextureId::new(),
            view: TextureViewId::new(),
            bytes: 48,
        }
    }
}

pub(super) fn suppress_replaced(
    published: Res<Published>,
    images: Res<RenderAssets<GpuImage>>,
    mut views: Query<&mut bevy::pbr::RenderViewLightProbes<bevy::light::IrradianceVolume>>,
) {
    let Some(v) = &published.volume else {
        return;
    };
    if !published.rejected(v.generation) && v.physical.matches(images.get(v.atlas)) {
        return;
    }
    published.reject(v.generation);
    let mut suppressed = 0;
    for mut probes in &mut views {
        let was_active = v.owner.skin_pose.is_some()
            && probes
                .active_coverage_probe(v.probe.into(), v.atlas)
                .is_some();
        probes.suppress_coverage_volume(v.probe.into(), v.atlas);
        if was_active
            && probes
                .active_coverage_probe(v.probe.into(), v.atlas)
                .is_none()
        {
            suppressed += 1;
        }
    }
    if suppressed != 0 {
        info!(
            "ray_irradiance skin_pose_raster_drop generation={} views={suppressed}",
            v.generation
        );
    }
}

#[derive(Clone, Copy)]
pub(super) struct AllocationId {
    asset: AssetId<Image>,
    generation: u64,
    grid: [u32; 3],
}

impl AllocationId {
    pub fn of(job: &Job) -> Self {
        Self {
            asset: job.atlas.id(),
            generation: job.id,
            grid: job.settings.grid,
        }
    }
}

/// Does not retain textures. Counts observed RTGI allocations while their exact GPU image
/// remains in RenderAssets. Driver padding, in-flight resources and unrelated images are outside this census.
#[derive(Default)]
pub(super) struct Inventory(HashMap<AssetId<Image>, Physical>);
impl Inventory {
    pub fn observe(
        &mut self,
        images: &RenderAssets<GpuImage>,
        dispatch: &super::Dispatch,
        frame: &mut super::timing::Frame,
    ) {
        self.0.retain(|id, p| {
            images
                .get(*id)
                .is_some_and(|gpu| p.texture == gpu.texture.id())
        });
        let job = dispatch.0.as_deref();
        if let Some(allocation) = job.map(AllocationId::of).or(dispatch.1)
            && let Some(gpu) = images.get(allocation.asset)
            && let Some(p) = Physical::checked(gpu, allocation.grid)
            && job
                .and_then(|j| j.physical.get())
                .is_none_or(|old| old == &p)
            && !self.0.contains_key(&allocation.asset)
        {
            self.0.insert(allocation.asset, p);
            frame.atlas_prepared = Some(p.receipt(allocation.generation));
        }
        frame.atlas_count = self.0.len();
        frame.atlas_bytes = self.0.values().map(|p| p.bytes).sum();
    }
}

#[cfg(test)]
mod tests;
