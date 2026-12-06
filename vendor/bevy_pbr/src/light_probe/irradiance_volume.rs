//! Irradiance volumes, also known as voxel global illumination.
//!
//! An *irradiance volume* is a cuboid voxel region consisting of
//! regularly-spaced precomputed samples of diffuse indirect light. They're
//! ideal if you have a dynamic object such as a character that can move about
//! static non-moving geometry such as a level in a game, and you want that
//! dynamic object to be affected by the light bouncing off that static
//! geometry.
//!
//! To use irradiance volumes, you need to precompute, or *bake*, the indirect
//! light in your scene. Bevy doesn't currently come with a way to do this.
//! Fortunately, [Blender] provides a [baking tool] as part of the Eevee
//! renderer, and its irradiance volumes are compatible with those used by Bevy.
//! The [`bevy-baked-gi`] project provides a tool, `export-blender-gi`, that can
//! extract the baked irradiance volumes from the Blender `.blend` file and
//! package them up into a `.ktx2` texture for use by the engine. See the
//! documentation in the `bevy-baked-gi` project for more details on this
//! workflow.
//!
//! Like all light probes in Bevy, irradiance volumes are 1×1×1 cubes, centered
//! on the origin, that can be arbitrarily scaled, rotated, and positioned in a
//! scene with the [`bevy_transform::components::Transform`] component. The 3D
//! voxel grid will be stretched to fill the interior of the cube, with linear
//! interpolation, and the illumination from the irradiance volume will apply to
//! all fragments within that bounding region.
//!
//! Bevy's irradiance volumes are based on Valve's [*ambient cubes*] as used in
//! *Half-Life 2* ([Mitchell 2006, slide 27]). These encode a single color of
//! light from the six 3D cardinal directions and blend the sides together
//! according to the surface normal. For an explanation of why ambient cubes
//! were chosen over spherical harmonics, see [Why ambient cubes?] below.
//!
//! If you wish to use a tool other than `export-blender-gi` to produce the
//! irradiance volumes, you'll need to pack the irradiance volumes in the
//! following format. The irradiance volume of resolution *(Rx, Ry, Rz)* is
//! expected to be a 3D texture of dimensions *(Rx, 2Ry, 3Rz)*. The unnormalized
//! texture coordinate *(s, t, p)* of the voxel at coordinate *(x, y, z)* with
//! side *S* ∈ *{-X, +X, -Y, +Y, -Z, +Z}* is as follows:
//!
//! ```text
//! s = x
//!
//! t = y + ⎰  0 if S ∈ {-X, -Y, -Z}
//!         ⎱ Ry if S ∈ {+X, +Y, +Z}
//!
//!         ⎧   0 if S ∈ {-X, +X}
//! p = z + ⎨  Rz if S ∈ {-Y, +Y}
//!         ⎩ 2Rz if S ∈ {-Z, +Z}
//! ```
//!
//! Visually, in a left-handed coordinate system with Y up, viewed from the
//! right, the 3D texture looks like a stacked series of voxel grids, one for
//! each cube side, in this order:
//!
//! | **+X** | **+Y** | **+Z** |
//! | ------ | ------ | ------ |
//! | **-X** | **-Y** | **-Z** |
//!
//! A terminology note: Other engines may refer to irradiance volumes as *voxel
//! global illumination*, *VXGI*, or simply as *light probes*. Sometimes *light
//! probe* refers to what Bevy calls a reflection probe. In Bevy, *light probe*
//! is a generic term that encompasses all cuboid bounding regions that capture
//! indirect illumination, whether based on voxels or not.
//!
//! Note that, if binding arrays aren't supported (e.g. on WebGPU or WebGL 2),
//! then only the closest irradiance volume to the view will be taken into
//! account during rendering. The required `wgpu` features are
//! [`bevy_render::settings::WgpuFeatures::TEXTURE_BINDING_ARRAY`] and
//! [`bevy_render::settings::WgpuFeatures::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING`].
//!
//! ## Why ambient cubes?
//!
//! This section describes the motivation behind the decision to use ambient
//! cubes in Bevy. It's not needed to use the feature; feel free to skip it
//! unless you're interested in its internal design.
//!
//! Bevy uses *Half-Life 2*-style ambient cubes (usually abbreviated as *HL2*)
//! as the representation of irradiance for light probes instead of the
//! more-popular spherical harmonics (*SH*). This might seem to be a surprising
//! choice, but it turns out to work well for the specific case of voxel
//! sampling on the GPU. Spherical harmonics have two problems that make them
//! less ideal for this use case:
//!
//! 1. The level 1 spherical harmonic coefficients can be negative. That
//!    prevents the use of the efficient [RGB9E5 texture format], which only
//!    encodes unsigned floating point numbers, and forces the use of the
//!    less-efficient [RGBA16F format] if hardware interpolation is desired.
//!
//! 2. As an alternative to RGBA16F, level 1 spherical harmonics can be
//!    normalized and scaled to the SH0 base color, as [Frostbite] does. This
//!    allows them to be packed in standard LDR RGBA8 textures. However, this
//!    prevents the use of hardware trilinear filtering, as the nonuniform scale
//!    factor means that hardware interpolation no longer produces correct results.
//!    The 8 texture fetches needed to interpolate between voxels can be upwards of
//!    twice as slow as the hardware interpolation.
//!
//! The following chart summarizes the costs and benefits of ambient cubes,
//! level 1 spherical harmonics, and level 2 spherical harmonics:
//!
//! | Technique                | HW-interpolated samples | Texel fetches | Bytes per voxel | Quality |
//! | ------------------------ | ----------------------- | ------------- | --------------- | ------- |
//! | Ambient cubes            |                       3 |             0 |              24 | Medium  |
//! | Level 1 SH, compressed   |                       0 |            36 |              16 | Low     |
//! | Level 1 SH, uncompressed |                       4 |             0 |              24 | Low     |
//! | Level 2 SH, compressed   |                       0 |            72 |              28 | High    |
//! | Level 2 SH, uncompressed |                       9 |             0 |              54 | High    |
//!
//! (Note that the number of bytes per voxel can be reduced using various
//! texture compression methods, but the overall ratios remain similar.)
//!
//! From these data, we can see that ambient cubes balance fast lookups (from
//! leveraging hardware interpolation) with relatively-small storage
//! requirements and acceptable quality. Hence, they were chosen for irradiance
//! volumes in Bevy.
//!
//! [*ambient cubes*]: https://advances.realtimerendering.com/s2006/Mitchell-ShadingInValvesSourceEngine.pdf
//!
//! [spherical harmonics]: https://en.wikipedia.org/wiki/Spherical_harmonic_lighting
//!
//! [RGB9E5 texture format]: https://www.khronos.org/opengl/wiki/Small_Float_Formats#RGB9_E5
//!
//! [RGBA16F format]: https://www.khronos.org/opengl/wiki/Small_Float_Formats#Low-bitdepth_floats
//!
//! [Frostbite]: https://media.contentapi.ea.com/content/dam/eacom/frostbite/files/gdc2018-precomputedgiobalilluminationinfrostbite.pdf#page=53
//!
//! [Mitchell 2006, slide 27]: https://advances.realtimerendering.com/s2006/Mitchell-ShadingInValvesSourceEngine.pdf#page=27
//!
//! [Blender]: http://blender.org/
//!
//! [baking tool]: https://docs.blender.org/manual/en/latest/render/eevee/light_probes/volume.html
//!
//! [`bevy-baked-gi`]: https://github.com/pcwalton/bevy-baked-gi
//!
//! [Why ambient cubes?]: #why-ambient-cubes

use bevy_ecs::query::Has;
use bevy_image::Image;
use bevy_light::IrradianceVolume;
use bevy_render::{
    render_asset::RenderAssets,
    render_resource::{
        binding_types, BindGroupLayoutEntryBuilder, Sampler, SamplerBindingType, TextureSampleType,
        TextureView,
    },
    renderer::{RenderAdapter, RenderDevice},
    texture::{FallbackImage, GpuImage},
};
use core::{num::NonZero, ops::Deref};

use bevy_asset::AssetId;

use crate::{
    binding_arrays_are_usable, RenderLightProbeFlags,
    RenderViewLightProbes, MAX_VIEW_LIGHT_PROBES,
};

use super::{IrradianceVolumeCoverage, LightProbeComponent};

/// On WebGL and WebGPU, we must disable irradiance volumes, as otherwise we can
/// overflow the number of texture bindings when deferred rendering is in use
/// (see issue #11885).
pub(crate) const IRRADIANCE_VOLUMES_ARE_USABLE: bool = cfg!(not(target_arch = "wasm32"));

/// All the bind group entries necessary for PBR shaders to access the
/// irradiance volumes exposed to a view.
pub(crate) enum RenderViewIrradianceVolumeBindGroupEntries<'a> {
    /// The version used when binding arrays aren't available on the current platform.
    Single {
        /// The texture view of the closest light probe.
        texture_view: &'a TextureView,
        /// A sampler used to sample voxels of the irradiance volume.
        sampler: &'a Sampler,
    },

    /// The version used when binding arrays are available on the current
    /// platform.
    Multiple {
        /// A texture view of the voxels of each irradiance volume, in the same
        /// order that they are supplied to the view (i.e. in the same order as
        /// `binding_index_to_cubemap` in [`RenderViewLightProbes`]).
        ///
        /// This is a vector of `wgpu::TextureView`s. But we don't want to import
        /// `wgpu` in this crate, so we refer to it indirectly like this.
        texture_views: Vec<&'a <TextureView as Deref>::Target>,

        /// A sampler used to sample voxels of the irradiance volumes.
        sampler: &'a Sampler,
    },
}

type SelectedAtlas<T> = (AssetId<Image>, T);

/// Resolve the first active probe only. If its image is missing, the single
/// binding uses the fallback texture even if another probe has an image.
fn resolve_single<T>(
    volumes: Option<&RenderViewLightProbes<IrradianceVolume>>,
    image: impl FnOnce(AssetId<Image>) -> Option<T>,
) -> (bool, Option<SelectedAtlas<T>>) {
    let candidate = volumes.and_then(|volumes| {
        let probe = volumes.render_light_probes.iter().find(|probe| probe.irradiance_active())?;
        let slot = usize::try_from(probe.texture_index).ok()?;
        volumes.binding_index_to_textures.get(slot).copied()
    });
    let selected = candidate.and_then(|id| image(id).map(|image| (id, image)));
    (candidate.is_some(), selected)
}

/// Keep every array slot aligned with the probe uniform. A suppressed slot or
/// a missing image binds the fallback without moving the following entries.
fn resolve_array<'a, T>(
    volumes: Option<&'a RenderViewLightProbes<IrradianceVolume>>,
    mut image: impl FnMut(AssetId<Image>) -> Option<T> + 'a,
) -> impl Iterator<Item = (usize, bool, Option<SelectedAtlas<T>>)> + 'a
where
    T: 'a,
{
    let atlases = volumes.map_or(&[][..], |volumes| volumes.binding_index_to_textures.as_slice());
    atlases.iter().copied().enumerate().map(move |(slot, id)| {
        let active = volumes.is_some_and(|volumes| !volumes.inactive_bindings[slot]);
        let selected = active.then(|| image(id)).flatten().map(|image| (id, image));
        (slot, active, selected)
    })
}

impl<'a> RenderViewIrradianceVolumeBindGroupEntries<'a> {
    /// Resolve each binding and optionally observe the real atlas or an active
    /// candidate whose GPU image is missing. Fallback padding is not a probe.
    pub(crate) fn get(
        render_view_irradiance_volumes: Option<&RenderViewLightProbes<IrradianceVolume>>,
        images: &'a RenderAssets<GpuImage>,
        fallback_image: &'a FallbackImage,
        render_device: &RenderDevice,
        render_adapter: &RenderAdapter,
        mut record: impl FnMut(usize, bool, Option<AssetId<Image>>),
    ) -> Self {
        let fallback = &fallback_image.d3;
        let image = |id| images.get(id);
        if !binding_arrays_are_usable(render_device, render_adapter) {
            let (active, atlas) = resolve_single(render_view_irradiance_volumes, image);
            record(0, active, atlas.map(|(id, _)| id));
            let (texture_view, sampler) = atlas.map_or(
                (&fallback.texture_view, &fallback.sampler),
                |(_, image)| (&image.texture_view, &image.sampler),
            );
            return Self::Single { texture_view, sampler };
        }

        let mut texture_views = Vec::with_capacity(MAX_VIEW_LIGHT_PROBES);
        let mut sampler = None;
        for (slot, active, atlas) in resolve_array(render_view_irradiance_volumes, image) {
            record(slot, active, atlas.map(|(id, _)| id));
            if let Some((_, image)) = atlas {
                texture_views.push(&*image.texture_view);
                sampler.get_or_insert(&image.sampler);
            } else {
                texture_views.push(&*fallback.texture_view);
            }
        }
        // D3D12 and Metal require a complete binding array.
        texture_views.resize(MAX_VIEW_LIGHT_PROBES, &*fallback.texture_view);
        Self::Multiple {
            texture_views,
            sampler: sampler.unwrap_or(&fallback.sampler),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::RenderLightProbe;

    fn two_probes() -> (RenderViewLightProbes<IrradianceVolume>, [AssetId<Image>; 2]) {
        let mut images = bevy_asset::Assets::<Image>::default();
        let authored = images.add(Image::default()).id();
        let runtime = images.add(Image::default()).id();
        let mut volumes = RenderViewLightProbes::<IrradianceVolume>::new();
        // Gather order determines the single probe, not the physical array order.
        volumes.binding_index_to_textures.extend([runtime, authored]);
        for texture_index in [1, 0] {
            volumes.render_light_probes.push(RenderLightProbe {
                texture_index,
                ..Default::default()
            });
        }
        (volumes, [authored, runtime])
    }

    #[test]
    fn irradiance_single_selects_nearest_or_fallback_even_with_a_ready_farther_image() {
        let (mut volumes, [authored, runtime]) = two_probes();
        assert_eq!(resolve_single(Some(&volumes), Some), (true, Some((authored, authored))));
        let only_runtime_ready = |id| (id == runtime).then_some(id);
        assert_eq!(resolve_single(Some(&volumes), only_runtime_ready), (true, None));
        volumes.render_light_probes[0].flags =
            u32::from(RenderLightProbeFlags::IRRADIANCE_VOLUME_INACTIVE.bits());
        assert_eq!(
            resolve_single(Some(&volumes), only_runtime_ready),
            (true, Some((runtime, runtime)))
        );
        assert_eq!(resolve_single(None, Some), (false, None));
    }

    #[cfg(feature = "render-debug")]
    #[test]
    fn irradiance_receipt_joins_only_real_physical_atlas_slots() {
        use crate::deferred::{IrradianceAtlasBindings, IrradianceBindingLayout};

        let (volumes, [authored, runtime]) = two_probes();
        let mut single = IrradianceAtlasBindings::default();
        single.layout = IrradianceBindingLayout::Single;
        let (active, nearest) = resolve_single(Some(&volumes), Some);
        single.record(0, active, nearest.map(|(id, _)| id));
        assert_eq!(single.bound_atlas_slots(), 1);
        assert_eq!(single.physical_slot(1, authored), Some(0));
        assert_eq!(single.physical_slot(0, runtime), None);

        let mut array = IrradianceAtlasBindings::default();
        array.layout = IrradianceBindingLayout::Array;
        let only_authored_ready = |id| (id == authored).then_some(id);
        for (slot, active, atlas) in resolve_array(Some(&volumes), only_authored_ready) {
            array.record(slot, active, atlas.map(|(id, _)| id));
        }
        assert_eq!(array.bound_atlas_slots(), 1);
        assert_eq!(array.missing_image_slots, 1);
        assert_eq!(array.physical_slot(1, authored), Some(1));
        assert_eq!(array.physical_slot(0, runtime), None);
    }

    #[test]
    fn irradiance_array_keeps_fallback_slots_in_place() {
        let (mut volumes, [authored, runtime]) = two_probes();
        let only_authored_ready = |id| (id == authored).then_some(id);
        assert_eq!(
            resolve_array(Some(&volumes), only_authored_ready).collect::<Vec<_>>(),
            [(0, true, None), (1, true, Some((authored, authored)))]
        );
        volumes.inactive_bindings[1] = true;
        assert_eq!(
            resolve_array(Some(&volumes), Some).collect::<Vec<_>>(),
            [(0, true, Some((runtime, runtime))), (1, false, None)]
        );
        assert_eq!(resolve_array(None, Some).count(), 0);
    }
}

/// Returns the bind group layout entries for the voxel texture and sampler
/// respectively.
pub(crate) fn get_bind_group_layout_entries(
    render_device: &RenderDevice,
    render_adapter: &RenderAdapter,
) -> [BindGroupLayoutEntryBuilder; 2] {
    let mut texture_3d_binding =
        binding_types::texture_3d(TextureSampleType::Float { filterable: true });
    if binding_arrays_are_usable(render_device, render_adapter) {
        texture_3d_binding =
            texture_3d_binding.count(NonZero::<u32>::new(MAX_VIEW_LIGHT_PROBES as _).unwrap());
    }

    [
        texture_3d_binding,
        binding_types::sampler(SamplerBindingType::Filtering),
    ]
}

impl LightProbeComponent for IrradianceVolume {
    type AssetId = AssetId<Image>;

    // Irradiance volumes can't be attached to the view, so we store nothing
    // here.
    type ViewLightProbeInfo = ();

    type QueryData = Has<IrradianceVolumeCoverage>;

    fn id(&self, image_assets: &RenderAssets<GpuImage>) -> Option<Self::AssetId> {
        if image_assets.get(&self.voxels).is_none() {
            None
        } else {
            Some(self.voxels.id())
        }
    }

    fn intensity(&self) -> f32 {
        self.intensity
    }

    fn flags(&self, has_coverage: &bool) -> RenderLightProbeFlags {
        let mut flags = RenderLightProbeFlags::empty();
        flags.set(
            RenderLightProbeFlags::AFFECTS_LIGHTMAPPED_MESH_DIFFUSE,
            self.affects_lightmapped_meshes,
        );
        flags.set(
            RenderLightProbeFlags::IRRADIANCE_VOLUME_COVERAGE,
            *has_coverage,
        );
        flags
    }

    fn create_render_view_light_probes(
        _: Option<&Self>,
        _: &RenderAssets<GpuImage>,
    ) -> RenderViewLightProbes<Self> {
        RenderViewLightProbes::new()
    }
}
