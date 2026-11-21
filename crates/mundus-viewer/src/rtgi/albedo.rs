//! One opted-in cooked material. Ray shading borrows the raster mip tail.
use crate::{SceneIndex, texture::TextureStream};
use bevy::{
    math::Affine2,
    mesh::UvChannel,
    prelude::*,
    render::render_resource::{Face, SamplerId, TextureId, TextureViewId},
};
use bevy::{
    pbr::PreparedMaterial,
    render::{
        Render, RenderApp, RenderSystems,
        erased_render_asset::ErasedRenderAssets,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        material_bind_groups::MaterialBindGroupAllocators,
        render_asset::RenderAssets,
        renderer::RenderDevice,
        texture::GpuImage,
    },
};
use mundus_world::BaseGeometry;
use std::sync::{Arc, Mutex};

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
        .add_systems(
            Render,
            (confirm, suppress_stale_volume)
                .chain()
                .in_set(RenderSystems::PrepareMeshes),
        );
}

fn suppress_stale_volume(
    published: Res<super::view::Published>,
    raster: Res<Raster>,
    mut views: Query<&mut bevy::pbr::RenderViewLightProbes<bevy::light::IrradianceVolume>>,
) {
    let Some(volume) = &published.volume else {
        return;
    };
    let Some(expected) = volume.owner.albedo else {
        return;
    };
    if raster.current() == Some(expected) && !published.rejected(volume.generation) {
        return;
    }
    if published.reject(volume.generation) {
        info!(
            "ray_irradiance reject_raster_binding generation={} atlas={:?}",
            volume.generation, volume.atlas
        );
    }
    // Gather already mapped cluster entity indices during extraction. Suppress
    // only this producer's exact volume before PrepareResources uploads them.
    for mut probes in &mut views {
        probes.suppress_coverage_volume(volume.probe.into(), volume.atlas);
    }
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
        let pair =
            super::raster_binding::prepared_pair(b.material, image, &materials, &allocators)?;
        Some(Binding {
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

pub(super) fn opaque_caster(mat: &StandardMaterial) -> bool {
    mat.alpha_mode == AlphaMode::Opaque
        && mat.cull_mode == Some(Face::Back)
        && !mat.double_sided
        && mat.depth_map.is_none()
        && mat.diffuse_transmission == 0.
        && mat.specular_transmission == 0.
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
            && opaque_caster(mat)
            && mat.base_color_channel == UvChannel::Uv0
            && mat.uv_transform == Affine2::IDENTITY
            && !mat.unlit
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
    fn changed_culling_parallax_or_transmission_cannot_certify_a_shadow_hit() {
        assert!(opaque_caster(&StandardMaterial::default()));
        for material in [
            StandardMaterial {
                cull_mode: None,
                ..default()
            },
            StandardMaterial {
                cull_mode: Some(Face::Front),
                ..default()
            },
            StandardMaterial {
                depth_map: Some(Handle::default()),
                ..default()
            },
            StandardMaterial {
                diffuse_transmission: 0.1,
                ..default()
            },
            StandardMaterial {
                specular_transmission: 0.1,
                ..default()
            },
        ] {
            assert!(!opaque_caster(&material));
        }
    }

    #[test]
    fn first_prepare_rejects_mismatching_coverage_and_a_late_receipt_cannot_restore_it() {
        use crate::rtgi::{
            Owner,
            view::{Published, Volume},
        };
        use bevy::{camera::visibility::RenderLayers, ecs::system::RunSystemOnce};

        let expected = Binding {
            candidate: Candidate {
                material: AssetId::default(),
                image: AssetId::default(),
                gpu: TextureId::new(),
                mip: 0,
            },
            view: TextureViewId::new(),
            sampler: SamplerId::new(),
        };
        for changed in [
            Binding {
                sampler: SamplerId::new(),
                ..expected
            },
            Binding {
                view: TextureViewId::new(),
                ..expected
            },
        ] {
            let mut world = World::new();
            let probe = world.spawn_empty().id();
            let eye = world.spawn_empty().id();
            let owner = Owner {
                albedo: Some(expected),
                uncertain_caster: None,
                exterior_revision: 1,
                space: "room".into(),
                revision: 1,
                crossing: 0,
                layers: RenderLayers::layer(1),
                eye,
            };
            world.init_resource::<Published>();
            let mut published = world.resource_mut::<Published>();
            published.volume = Some(Volume {
                owner: owner.clone(),
                generation: 1,
                atlas: AssetId::default(),
                probe,
                field: mundus_world::Bounds {
                    min: [0.; 3],
                    max: [1.; 3],
                },
                terrain_aabb_overlaps_field: None,
            });
            published.expected = Some(1);
            published.acknowledge(1);
            let raster = Raster {
                requested: Some(expected.candidate),
                ..default()
            };
            *raster.prepared.lock().unwrap() = Some(expected);
            let prepared = raster.prepared.clone();
            world.insert_resource(raster);
            world.run_system_once(suppress_stale_volume).unwrap();
            assert!(world.resource::<Published>().capture_ready());
            *prepared.lock().unwrap() = Some(changed);
            world.run_system_once(suppress_stale_volume).unwrap();
            world.resource::<Published>().acknowledge(1);
            assert!(!world.resource::<Published>().capture_ready());
            *prepared.lock().unwrap() = Some(expected);
            world.run_system_once(suppress_stale_volume).unwrap();
            assert!(world.resource::<Published>().rejected(1));

            let mut published = world.resource_mut::<Published>();
            let volume = published.volume.as_mut().unwrap();
            volume.generation = 2;
            volume.owner.albedo = None;
            published.expected = Some(2);
            published.acknowledge(2);
            *prepared.lock().unwrap() = Some(changed);
            world.run_system_once(suppress_stale_volume).unwrap();
            assert!(world.resource::<Published>().capture_ready());
        }
    }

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
