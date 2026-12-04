//! One opted-in cooked material. Ray shading borrows the raster mip tail.
use crate::{SceneIndex, stream::material_textures::MaterialTextures, texture::TextureStream};
use bevy::{
    math::Affine2,
    mesh::UvChannel,
    prelude::*,
    render::render_resource::{Face, SamplerId, TextureId, TextureViewId},
};
use bevy::{
    pbr::PreparedMaterial,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        erased_render_asset::ErasedRenderAssets,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        material_bind_groups::MaterialBindGroupAllocators,
        render_asset::{AssetExtractionSystems, ExtractedAssets, RenderAssets},
        renderer::RenderDevice,
        texture::GpuImage,
    },
};
use mundus_world::{BaseAlpha, BaseGeometry};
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
        if self.requested != wanted
            && let Some(candidate) = wanted.filter(|b| b.mask_cutoff.is_some() && b.mip != 0)
        {
            info!(
                "ray_irradiance albedo_tail_fallback material={:?} image={:?} texture={:?} source_mip={}",
                candidate.material, candidate.image, candidate.gpu, candidate.mip
            );
        }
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

pub(super) const EVIDENCE_BYTES: usize = 80;

pub(super) fn report(
    bytes: &[u8],
    generation: u64,
    b: Binding,
    rigid_hits: u32,
    rigid_lit: u32,
) -> Result<(), String> {
    if bytes.len() != EVIDENCE_BYTES {
        return Err("invalid ray material evidence length".into());
    }
    let word = |i: usize| u32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().unwrap());
    if let Some(bits) = b.candidate.mask_cutoff {
        info!(
            "ray_irradiance alpha_candidates generation={generation} texture={:?} mip={} cutoff={} holes={} confirmed={} mip_unknown={} side_unknown={}",
            b.candidate.gpu,
            b.candidate.mip,
            f32::from_bits(bits),
            word(16),
            word(17),
            word(18),
            word(19)
        );
    }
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

/// A streamed image is immutable. Bevy can re-upload Modified image content
/// into the same physical texture and keep its view and sampler. Quarantine
/// the two possible stream allocations until a fresh handle replaces them.
#[derive(Resource)]
pub(super) struct MaskImages {
    slot: usize,
    // Order follows TextureStream::active_images (resident, uploading).
    tracked: [Option<MaskImage>; 2],
}

#[derive(Clone, Copy)]
struct MaskImage {
    id: AssetId<Image>,
    extracted: bool,
    changed: bool,
}

impl MaskImages {
    fn update(
        &mut self,
        active: [Option<AssetId<Image>>; 2],
        added: impl Fn(AssetId<Image>) -> bool,
        modified: impl Fn(AssetId<Image>) -> bool,
    ) {
        self.tracked = active.map(|image| {
            let id = image?;
            let mut state = self
                .tracked
                .iter()
                .flatten()
                .find(|s| s.id == id)
                .copied()
                .unwrap_or(MaskImage {
                    id,
                    extracted: false,
                    changed: false,
                });
            // Same-handle replacement can emit Added again after Remove. The
            // first extraction alone belongs to the immutable streamed payload.
            let uploading = added(id);
            state.changed |= modified(id) || (uploading && state.extracted);
            state.extracted |= uploading;
            Some(state)
        });
    }

    fn current(&self, id: AssetId<Image>) -> bool {
        self.tracked
            .iter()
            .flatten()
            .any(|s| s.id == id && s.extracted && !s.changed)
    }
}

fn track_mask_images(
    textures: Extract<Res<TextureStream>>,
    extracted: Res<ExtractedAssets<GpuImage>>,
    mut mask: ResMut<MaskImages>,
) {
    let active = textures.active_images(mask.slot);
    mask.update(
        active,
        |id| extracted.added.contains(&id),
        |id| extracted.modified.contains(&id),
    );
}

pub(super) fn install(app: &mut App, selection: Selection) {
    app.init_resource::<Raster>()
        .add_plugins(ExtractResourcePlugin::<Raster>::default());
    let render = app.sub_app_mut(RenderApp);
    if matches!(selection.alpha, BaseAlpha::Mask { .. }) {
        render
            .insert_resource(MaskImages {
                slot: selection.texture,
                tracked: [None; 2],
            })
            .add_systems(
                ExtractSchedule,
                track_mask_images.after(AssetExtractionSystems),
            );
    }
    render
        .insert_resource(Enabled)
        .add_systems(Render, confirm.in_set(RenderSystems::PrepareMeshes));
}

pub(super) fn suppress_stale_volume(
    published: Res<super::view::Published>,
    raster: Option<Res<Raster>>,
    mut views: Query<&mut bevy::pbr::RenderViewLightProbes<bevy::light::IrradianceVolume>>,
) {
    let Some(volume) = &published.volume else {
        return;
    };
    let draws_current = volume.owner.draws_current();
    let material_current = volume
        .owner
        .albedo
        .is_none_or(|expected| raster.as_ref().and_then(|r| r.current()) == Some(expected));
    if draws_current && material_current && !published.rejected(volume.generation) {
        return;
    }
    if published.reject(volume.generation) {
        info!(
            "ray_irradiance reject_raster_binding generation={} atlas={:?} draws_current={draws_current} material_current={material_current}",
            volume.generation, volume.atlas
        );
    }
    // Gather already mapped cluster entity indices during extraction. Suppress
    // only this producer's exact volume before PrepareResources uploads them.
    for mut probes in &mut views {
        probes.suppress_coverage_volume(volume.probe.into(), volume.atlas);
    }
}

pub(super) fn confirm(
    rt: Res<Raster>,
    images: Res<RenderAssets<GpuImage>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    allocators: Res<MaterialBindGroupAllocators>,
    device: Res<RenderDevice>,
    default_sampler: Res<bevy::render::texture::DefaultImageSampler>,
    sampler_descriptor: Res<bevy::render::render_resource::DefaultImageSamplerDescriptor>,
    mask_images: Option<Res<MaskImages>>,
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
        if let Some(bits) = b.mask_cutoff {
            // Integer mip sampling brackets raster's fractional LOD only for
            // an isotropic sampler with the same minification/magnification filter.
            let desc = sampler_descriptor.as_wgpu();
            // A coarse-only stream tail can turn a real cutout into a solid
            // card. Wait for the source's complete mip chain before classifying.
            if b.mip != 0
                || !mask_images.as_ref()?.current(b.image)
                || image.texture_view_descriptor.is_some()
                || image.sampler.id() != default_sampler.id()
                || desc.anisotropy_clamp != 1
                || desc.mag_filter != desc.min_filter
                || materials.get(b.material.untyped())?.properties.alpha_mode
                    != AlphaMode::Mask(f32::from_bits(bits))
            {
                return None;
            }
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
    pub textures: MaterialTextures,
    pub color: [f32; 3],
    pub alpha: BaseAlpha,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Candidate {
    pub material: AssetId<StandardMaterial>,
    pub image: AssetId<Image>,
    pub gpu: TextureId,
    pub mip: u32,
    pub mask_cutoff: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Binding {
    pub candidate: Candidate,
    pub view: TextureViewId,
    pub sampler: SamplerId,
}

pub(crate) fn raster_caster(alpha: BaseAlpha, mat: &StandardMaterial) -> bool {
    let expected = match alpha {
        BaseAlpha::Opaque {} => AlphaMode::Opaque,
        BaseAlpha::Mask { cutoff } => AlphaMode::Mask(cutoff),
        BaseAlpha::Blend { .. } => return false,
    };
    mat.alpha_mode == expected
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
        let record = &index.0.render_bases()[base];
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
        if matches!(record.alpha, BaseAlpha::Blend { .. }) || index.0.meshes()[mesh].skin.is_some()
        {
            return Err(format!(
                "ray albedo base {id} requires an opaque or alpha-masked rigid mesh"
            ));
        }
        Ok(Self {
            base,
            mesh,
            texture,
            textures: MaterialTextures::for_base(record, &index.2),
            color: record.color,
            alpha: record.alpha,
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
            && raster_caster(self.alpha, mat)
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
            mask_cutoff: match self.alpha {
                BaseAlpha::Mask { cutoff } => Some(cutoff.to_bits()),
                _ => None,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_place_edits_stay_unknown_across_promotion_until_a_fresh_tail_is_bound() {
        let mut images = Assets::<Image>::default();
        let a = images.add(Image::default()).id();
        let b = images.add(Image::default()).id();
        let c = images.add(Image::default()).id();
        let mut mask = MaskImages {
            slot: 0,
            tracked: [None; 2],
        };
        mask.update([Some(a), Some(b)], |_| true, |id| id == b);
        assert!(mask.current(a));
        assert!(!mask.current(b));
        mask.update([Some(b), None], |_| false, |_| false);
        assert!(!mask.current(b));
        mask.update([Some(c), None], |_| false, |_| false);
        assert!(!mask.current(c));
        mask.update([Some(c), None], |id| id == c, |_| false);
        assert!(mask.current(c));
        mask.update([Some(c), None], |id| id == c, |_| false);
        assert!(!mask.current(c));
    }

    #[test]
    fn mask_requires_the_authored_cutoff_and_an_ordinary_single_sided_material() {
        let alpha = BaseAlpha::Mask { cutoff: 0.4 };
        let mut raster = StandardMaterial {
            alpha_mode: AlphaMode::Mask(0.4),
            ..default()
        };
        assert!(raster_caster(alpha, &raster));
        assert!(!raster_caster(BaseAlpha::Opaque {}, &raster));
        assert!(!raster_caster(BaseAlpha::Mask { cutoff: 0.5 }, &raster));
        assert!(!raster_caster(BaseAlpha::Blend { opacity: 0.4 }, &raster));
        raster.cull_mode = None;
        assert!(!raster_caster(alpha, &raster));
        raster.cull_mode = Some(Face::Back);
        raster.double_sided = true;
        assert!(!raster_caster(alpha, &raster));
    }

    #[test]
    fn changed_culling_parallax_or_transmission_cannot_certify_a_shadow_hit() {
        assert!(raster_caster(
            BaseAlpha::Opaque {},
            &StandardMaterial::default()
        ));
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
            assert!(!raster_caster(BaseAlpha::Opaque {}, &material));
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
                mask_cutoff: None,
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
                mounted_skin_root: None,
                skin_pose: None,
                spot: None,
                draws: None,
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
                physical: crate::rtgi::atlas::Physical::test_value(),
                probe,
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
                mask_cutoff: None,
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
