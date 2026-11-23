//! Current streamed ownership for a closed masked C3 caster cohort.

use super::super::tile_upload::CasterArena;
use crate::{
    config::MaskedShadowReplacement,
    geometry::MeshStream,
    stream::{CookedShadowLease, CookedShadowPages},
    texture::{ResidentShadowTail, TextureStream},
};
use bevy::{
    math::Affine3A,
    pbr::{PreparedMaskedShadowDraw, StaticMeshInstanceBuffers, StaticMeshInstances},
    prelude::*,
    render::{
        render_asset::RenderAssets,
        render_resource::{DefaultImageSampler, DefaultImageSamplerDescriptor},
        sync_world::{MainEntity, MainEntityHashMap},
        texture::GpuImage,
    },
};
use mundus_world::PlacementPages;
use std::{sync::Weak, time::Instant};

#[derive(Clone)]
pub(super) struct Owners {
    mesh: AssetId<Mesh>,
    texture: ResidentShadowTail,
    pages: Vec<Weak<CookedShadowLease>>,
}

impl Owners {
    pub(super) fn capture(
        profile: &MaskedShadowReplacement,
        placements: &PlacementPages,
        pages: &CookedShadowPages<'_>,
        geometry: &MeshStream,
        textures: &TextureStream,
        deadline: Instant,
    ) -> Option<Self> {
        let world = placements.source().1;
        let slot = world
            .textures
            .iter()
            .position(|asset| asset.id == profile.texture_id)?;
        let texture = textures.shadow_tail(slot)?;
        if texture.base_mip != profile.base_mip
            || texture.digest != blake3::Hash::from_hex(&profile.mip_digest).ok()?
        {
            return None;
        }
        let mesh = geometry.confirmed_shadow_level(&profile.mesh_id, profile.mesh_level)?;
        let pages = profile
            .groups
            .iter()
            .map(|group| {
                (Instant::now() < deadline).then_some(())?;
                Some(pages.ready_page(group.page)?.lease())
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            mesh,
            texture,
            pages,
        })
    }

    fn current(
        &self,
        profile: &MaskedShadowReplacement,
        geometry: &MeshStream,
        textures: &TextureStream,
    ) -> bool {
        geometry.confirmed_shadow_level(&profile.mesh_id, profile.mesh_level) == Some(self.mesh)
            && textures.shadow_tail(self.texture.slot).as_ref() == Some(&self.texture)
            && self.pages.iter().all(|page| page.strong_count() > 0)
    }
}

impl PartialEq for Owners {
    fn eq(&self, other: &Self) -> bool {
        self.mesh == other.mesh
            && self.texture == other.texture
            && self.pages.len() == other.pages.len()
            && self
                .pages
                .iter()
                .zip(&other.pages)
                .all(|(a, b)| a.ptr_eq(b))
    }
}

pub(super) struct Claims {
    mesh: AssetId<Mesh>,
    texture: ResidentShadowTail,
    groups: MainEntityHashMap<Group>,
    cutoff: u32,
    vertex_count: u32,
    index_count: u32,
}

struct Group {
    source_mesh: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    members: usize,
    poses: Weak<[Affine3A]>,
    page: Weak<CookedShadowLease>,
}

impl Claims {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn collect(
        profile: &MaskedShadowReplacement,
        owners: &Owners,
        pages: &CookedShadowPages<'_>,
        geometry: &MeshStream,
        textures: &TextureStream,
        instances: &Query<(&StaticMeshInstances, &Mesh3d)>,
        arena: &CasterArena,
        deadline: Instant,
    ) -> Option<Self> {
        if !owners.current(profile, geometry, textures) {
            return None;
        }
        let masked = arena.masked.as_ref()?;
        let mesh_info = arena
            .source
            .world()
            .meshes
            .get(masked.mesh.slot)?
            .lods
            .get(masked.mesh.level)?;
        let texture = &owners.texture;
        arena.alpha_tail(
            texture.slot,
            texture.base_mip,
            &texture.tail,
            texture.digest,
        )?;
        let mut groups = MainEntityHashMap::default();
        for (wanted, owner) in profile.groups.iter().zip(&owners.pages) {
            let page = pages.ready_page(wanted.page)?;
            if !owner.ptr_eq(&page.lease()) {
                return None;
            }
            let packet = arena.payloads.current_payload(wanted.page)?;
            let first = page.member_by_ordinal(*wanted.ordinals.first()?)?;
            let members = wanted.ordinals.len();
            let (instance, source_mesh) = instances.get(first.entity).ok()?;
            if first.num_members as usize != members || instance.transforms().len() != members {
                return None;
            }
            for (&ordinal, actual) in wanted.ordinals.iter().zip(instance.transforms()) {
                if Instant::now() >= deadline {
                    return None;
                }
                let member = page.member_by_ordinal(ordinal)?;
                let (key, pose) = packet.caster(ordinal)?;
                let expected = crate::transform(pose).compute_affine();
                if key != masked.key
                    || pose != member.record.pose
                    || member.entity != first.entity
                    || member.material != first.material
                    || member.num_members != first.num_members
                    || expected.matrix3.determinant() <= 0.
                    || *actual != expected
                {
                    return None;
                }
            }
            if groups
                .insert(
                    first.entity.into(),
                    Group {
                        source_mesh: source_mesh.id(),
                        material: first.material,
                        members,
                        poses: instance.pose_lifetime(),
                        page: owner.clone(),
                    },
                )
                .is_some()
            {
                return None;
            }
        }
        Some(Self {
            mesh: owners.mesh,
            texture: owners.texture.clone(),
            groups,
            cutoff: profile.cutoff.to_bits(),
            vertex_count: mesh_info.vertices,
            index_count: mesh_info.indices,
        })
    }

    pub(super) fn meshes(&self) -> impl Iterator<Item = AssetId<Mesh>> + '_ {
        self.groups.values().map(|group| group.source_mesh)
    }

    pub(super) fn contains(&self, entity: MainEntity) -> bool {
        self.groups.contains_key(&entity)
    }

    /// Recheck the current prepared command against the arena's immutable profile.
    pub(super) fn matches_draw(&self, world: &World, draw: &PreparedMaskedShadowDraw) -> bool {
        let validate = || {
            let group = self.groups.get(&draw.entity)?;
            let tail = &self.texture;
            let models = world.get_resource::<StaticMeshInstanceBuffers>()?;
            if draw.mesh != group.source_mesh
                || draw.effective_mesh != self.mesh
                || draw.material != group.material
                || draw.instances.len() != group.members
                || draw.cutoff_bits != self.cutoff
                || draw.image != tail.image
                || draw.vertex_count != self.vertex_count
                || draw.indices.len() != self.index_count as usize
                || draw.index_format != wgpu::IndexFormat::Uint32
                || draw.stock_pipeline != draw.selected_pipeline
                || draw.front_face != wgpu::FrontFace::Ccw
                || draw.cull_mode != Some(wgpu::Face::Back)
                || draw.emulated_unclipped_depth
                || !models.matches_cooked_poses(draw.entity, &group.poses)
                || group.page.strong_count() == 0
            {
                return None;
            }
            tail.bound_sampler(
                world
                    .get_resource::<RenderAssets<GpuImage>>()?
                    .get(draw.image)?,
                (draw.texture_view, draw.sampler),
                world.get_resource::<DefaultImageSampler>()?,
                world.get_resource::<DefaultImageSamplerDescriptor>()?,
            )
        };
        validate().is_some()
    }
}
