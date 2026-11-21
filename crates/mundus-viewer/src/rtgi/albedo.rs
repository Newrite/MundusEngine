//! One opted-in cooked material. Ray shading borrows the raster mip tail.
use crate::{SceneIndex, texture::TextureStream};
use bevy::{
    math::Affine2,
    mesh::UvChannel,
    prelude::*,
    render::render_resource::{SamplerId, TextureId, TextureViewId},
};
use bevy::{
    pbr::PreparedMaterial,
    render::{
        RenderApp,
        erased_render_asset::ErasedRenderAssets,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        material_bind_groups::MaterialBindGroupAllocators,
        render_asset::RenderAssets,
        renderer::{RenderDevice, RenderGraph},
        texture::GpuImage,
    },
};
use mundus_world::BaseGeometry;
use std::{
    any::TypeId,
    sync::{Arc, Mutex},
};

#[derive(Resource, Clone, Default, ExtractResource)]
#[extract_app(RenderApp)]
pub(super) struct Raster {
    requested: Option<Candidate>,
    unavailable: Option<(AssetId<StandardMaterial>, bool)>,
    prepared: Arc<Mutex<Option<Binding>>>,
}

impl Raster {
    pub fn request(
        &mut self,
        selection: Selection,
        material: Option<AssetId<StandardMaterial>>,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) {
        let wanted = material.and_then(|id| selection.binding(id, textures, materials));
        let unavailable = material
            .filter(|_| wanted.is_none())
            .map(|id| (id, textures.confirmed_tail(selection.texture).is_some()));
        if self.unavailable != unavailable
            && let Some((id, resident)) = unavailable
        {
            info!(
                "ray_irradiance albedo_unavailable material={id:?} slot={} resident_tail={resident}",
                selection.texture
            );
        }
        self.unavailable = unavailable;
        self.requested = wanted;
    }

    pub fn current(&self) -> Option<Binding> {
        self.prepared
            .lock()
            .unwrap()
            .filter(|binding| Some(binding.candidate) == self.requested)
    }
}

#[derive(Resource)]
pub(super) struct Enabled;

pub(super) fn report(
    bytes: &[u8],
    generation: u64,
    b: Binding,
    rigid_hits: u32,
    rigid_lit: u32,
) -> Result<(), String> {
    let word = |i: usize| u32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().unwrap());
    let floats = |i: usize| f32::from_bits(word(i));
    let (sampled, lit, tri) = (word(0), word(1), word(2));
    let (bary, uv) = ([floats(4), floats(5)], [floats(6), floats(7)]);
    let albedo = [floats(8), floats(9), floats(10)];
    let cosine = floats(11);
    let incident = [floats(12), floats(13), floats(14)];
    if sampled > rigid_hits
        || lit > rigid_lit
        || lit > sampled
        || !albedo
            .into_iter()
            .chain(incident)
            .chain(uv)
            .all(f32::is_finite)
    {
        return Err("invalid textured ray readback".into());
    }
    info!(
        "ray_irradiance albedo_hit generation={generation} texture={:?} source_mip={} sampled={sampled} lit={lit} first_lit_triangle={tri} bary={bary:?} uv={uv:?} albedo={albedo:?} cosine={cosine} incident={incident:?}",
        b.candidate.gpu, b.candidate.mip
    );
    Ok(())
}

pub(super) fn install(app: &mut App) {
    app.init_resource::<Raster>()
        .add_plugins(ExtractResourcePlugin::<Raster>::default());
    app.sub_app_mut(RenderApp)
        .insert_resource(Enabled)
        .add_systems(RenderGraph, confirm.before(super::gpu::update));
}

fn confirm(
    rt: Res<Raster>,
    images: Res<RenderAssets<GpuImage>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    allocators: Res<MaterialBindGroupAllocators>,
    device: Res<RenderDevice>,
) {
    let next = rt.requested.and_then(|b| {
        let image = images.get(b.image)?;
        if image.texture.id() != b.gpu
            || !image.had_data
            || image.texture.format() != wgpu::TextureFormat::Rgba8UnormSrgb
            || device.limits().max_storage_buffers_per_shader_stage < 8
        {
            return None;
        }
        let material = materials.get(b.material.untyped())?;
        let pair = allocators
            .get(&TypeId::of::<StandardMaterial>())?
            .sampled_texture_2d(material.binding, 1, 2)?;
        (pair == (image.texture_view.id(), image.sampler.id())).then_some(Binding {
            candidate: b,
            view: pair.0,
            sampler: pair.1,
        })
    });
    let mut prepared = rt.prepared.lock().unwrap();
    if *prepared != next {
        if let Some(Binding {
            candidate: b,
            view,
            sampler,
        }) = next
        {
            info!(
                "ray_irradiance albedo_raster material={:?} source_mip={} image={:?} texture={:?} view={view:?} sampler={sampler:?}",
                b.material, b.mip, b.image, b.gpu
            );
        } else {
            info!("ray_irradiance albedo_raster withdrawn");
        }
        *prepared = next;
    }
}

#[derive(Clone, Copy)]
pub(super) struct Selection {
    pub base: usize,
    pub mesh: usize,
    pub texture: usize,
    pub color: [f32; 3],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Candidate {
    pub material: AssetId<StandardMaterial>,
    pub image: AssetId<Image>,
    pub gpu: TextureId,
    pub mip: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Binding {
    pub candidate: Candidate,
    pub view: TextureViewId,
    pub sampler: SamplerId,
}

impl Selection {
    pub(super) fn resolve(index: &SceneIndex, id: &str) -> Result<Self, String> {
        let base = *index
            .2
            .bases
            .get(id)
            .ok_or_else(|| format!("unknown ray albedo base {id}"))?;
        let record = &index.0.base_objects[base];
        let BaseGeometry::Mesh { mesh } = &record.geometry else {
            return Err(format!("ray albedo base {id} requires a cooked mesh"));
        };
        let mesh = index.2.meshes[mesh];
        let texture = record
            .base_color_texture
            .as_ref()
            .and_then(|t| index.2.textures.get(t))
            .copied()
            .ok_or_else(|| format!("ray albedo base {id} needs a streamed base color texture"))?;
        if !record.alpha.is_opaque() || index.0.meshes[mesh].skin.is_some() {
            return Err(format!(
                "ray albedo base {id} requires an opaque rigid mesh"
            ));
        }
        Ok(Self {
            base,
            mesh,
            texture,
            color: record.color,
        })
    }

    pub(super) fn binding(
        self,
        id: AssetId<StandardMaterial>,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> Option<Candidate> {
        let (image, gpu, mip) = textures.confirmed_tail(self.texture)?;
        let mat = materials.get(id)?;
        let [r, g, b] = self.color;
        // World placement material contracts. A changed/replaced material falls
        // back to unknown until its actual raster state is supported again.
        (mat.base_color_texture.as_ref()?.id() == image
            && mat.base_color == Color::srgb(r, g, b)
            && mat.alpha_mode == AlphaMode::Opaque
            && mat.base_color_channel == UvChannel::Uv0
            && mat.uv_transform == Affine2::IDENTITY
            && !mat.unlit
            && !mat.double_sided
            && mat.metallic == 0.
            && mat.metallic_roughness_texture.is_none()
            && mat.normal_map_texture.is_none())
        .then_some(Candidate {
            material: id,
            image,
            gpu,
            mip,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_resident_gpu_tail_under_the_same_image_id_revokes_the_sample() {
        let fine = Binding {
            candidate: Candidate {
                material: AssetId::default(),
                image: AssetId::default(),
                gpu: TextureId::new(),
                mip: 0,
            },
            view: TextureViewId::new(),
            sampler: SamplerId::new(),
        };
        let coarse = Binding {
            candidate: Candidate {
                gpu: TextureId::new(),
                mip: 3,
                ..fine.candidate
            },
            ..fine
        };
        let mut raster = Raster {
            requested: Some(fine.candidate),
            ..default()
        };
        assert!(raster.current().is_none());
        *raster.prepared.lock().unwrap() = Some(fine);
        assert_eq!(raster.current(), Some(fine));
        raster.requested = Some(coarse.candidate);
        assert!(raster.current().is_none());
        *raster.prepared.lock().unwrap() = Some(coarse);
        assert_eq!(raster.current(), Some(coarse));
        raster.requested = None;
        assert!(raster.current().is_none());
        raster.requested = Some(fine.candidate);
        assert!(raster.current().is_none());
        *raster.prepared.lock().unwrap() = Some(fine);
        assert_eq!(raster.current(), Some(fine));
        // A prepared view or sampler can change while the image and mip IDs
        // stay equal. Both must invalidate the field owner on their own.
        for rebound in [
            Binding {
                view: TextureViewId::new(),
                ..fine
            },
            Binding {
                sampler: SamplerId::new(),
                ..fine
            },
        ] {
            *raster.prepared.lock().unwrap() = Some(rebound);
            assert_ne!(raster.current(), Some(fine));
            assert_eq!(raster.current(), Some(rebound));
        }
    }
}
