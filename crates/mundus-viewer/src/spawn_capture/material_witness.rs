use bevy::{ecs::system::SystemParam, prelude::*};
use mundus_world::{BaseAlpha, BaseGeometry, BaseMaterial, TextureFormat};
use serde::{Deserialize, Serialize};

use crate::{SceneIndex, geometry::handle_text, stream::Stream, texture::TextureStream};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Target {
    Placement(String),
    PrimitiveBase(String),
    PlacementSlot { placement: String, slot: String },
}

impl Target {
    pub(super) fn is_valid(&self) -> bool {
        match self {
            Self::Placement(id) | Self::PrimitiveBase(id) => !id.is_empty(),
            Self::PlacementSlot { placement, slot } => !placement.is_empty() && !slot.is_empty(),
        }
    }
}

#[derive(SystemParam)]
pub(crate) struct Sources<'w, 's> {
    memory: Res<'w, crate::memory::Memory>,
    index: Res<'w, SceneIndex>,
    materials: Res<'w, Assets<StandardMaterial>>,
    draws: Query<'w, 's, (&'static Mesh3d, &'static MeshMaterial3d<StandardMaterial>)>,
}

impl Sources<'_, '_> {
    pub(super) fn confirmed_resource_bytes(&self) -> (u64, u64) {
        let (gpu, _) = self.memory.allocation_snapshots();
        (gpu.texture_confirmed, gpu.mesh_confirmed)
    }
}

#[derive(Serialize)]
pub(crate) struct Binding<'a> {
    target: &'a Target,
    base: String,
    entity: u64,
    mesh_handle: String,
    material_handle: String,
    alpha_mode: String,
    base_color_linear: [f32; 4],
    base_color_srgb: [f32; 4],
    base_color_texture: Option<String>,
    texture_image_handle: Option<String>,
    texture_gpu_id: Option<String>,
}

impl Binding<'_> {
    /// Compare the installed renderer binding against a prepared native surface.
    pub(crate) fn matches_surface(&self, surface: BaseMaterial<'_>) -> bool {
        let (alpha, opacity) = match surface.alpha {
            BaseAlpha::Opaque {} => (AlphaMode::Opaque, 1.0),
            BaseAlpha::Mask { cutoff } => (AlphaMode::Mask(cutoff), 1.0),
            BaseAlpha::Blend { opacity } => (AlphaMode::Blend, opacity),
        };
        let expected = [
            surface.color[0],
            surface.color[1],
            surface.color[2],
            opacity,
        ];
        self.alpha_mode == format!("{alpha:?}")
            && self.base_color_texture.as_deref() == surface.base_color_texture
            && self
                .base_color_srgb
                .iter()
                .zip(expected)
                .all(|(&actual, expected)| (actual - expected).abs() <= 0.0001)
    }
}
pub(crate) fn bindings<'a>(
    targets: &'a [Target],
    space: &str,
    stream: &Stream,
    textures: &TextureStream,
    sources: &Sources,
) -> Option<Vec<Binding<'a>>> {
    targets
        .iter()
        .map(|target| capture(target, space, stream, textures, sources))
        .collect()
}

fn capture<'a>(
    target: &'a Target,
    space: &str,
    stream: &Stream,
    textures: &TextureStream,
    sources: &Sources,
) -> Option<Binding<'a>> {
    let (base, entity, mesh, material) = match target {
        Target::Placement(id) | Target::PlacementSlot { placement: id, .. } => {
            let draw = match target {
                Target::PlacementSlot { slot, .. } => {
                    stream.mesh_placement_named_slot(space, id, slot, &sources.index.0)?
                }
                _ => stream.mesh_placement(space, id)?,
            };
            (
                draw.record.base.as_str(),
                draw.entity,
                draw.mesh,
                draw.material,
            )
        }
        Target::PrimitiveBase(base) => {
            let slot = *sources.index.2.bases.get(base)?;
            if !matches!(
                sources.index.0.render_bases()[slot].geometry,
                BaseGeometry::Primitive { .. }
            ) {
                return None;
            }
            let (entity, mesh, material) = stream.primitive_material_draw(space, slot)?;
            (base.as_str(), entity, mesh, material)
        }
    };
    let (installed_mesh, installed_material) = sources.draws.get(entity).ok()?;
    if installed_mesh.id() != mesh || installed_material.id() != material {
        return None;
    }
    let material_asset = sources.materials.get(material)?;
    let base_color_slot = stream
        .texture_bindings()
        .find_map(|(room, slot, role, owner)| {
            (room == space && owner == material && role == TextureFormat::BaseColorSrgb)
                .then_some(slot)
        });
    let (base_color_texture, texture_image_handle, texture_gpu_id) = match base_color_slot {
        Some(slot) => {
            let (image, texture, _) = textures.confirmed_tail(slot)?;
            if material_asset.base_color_texture.as_ref()?.id() != image {
                return None;
            }
            (
                Some(sources.index.0.textures().get(slot)?.id.clone()),
                Some(handle_text(image)),
                Some(format!("{texture:?}")),
            )
        }
        None => (
            None,
            material_asset
                .base_color_texture
                .as_ref()
                .map(|image| handle_text(image.id())),
            None,
        ),
    };
    let linear = material_asset.base_color.to_linear();
    let srgb = material_asset.base_color.to_srgba();
    Some(Binding {
        target,
        base: base.to_owned(),
        entity: entity.to_bits(),
        mesh_handle: handle_text(mesh),
        material_handle: handle_text(material),
        alpha_mode: format!("{:?}", material_asset.alpha_mode),
        base_color_linear: [linear.red, linear.green, linear.blue, linear.alpha],
        base_color_srgb: [srgb.red, srgb.green, srgb.blue, srgb.alpha],
        base_color_texture,
        texture_image_handle,
        texture_gpu_id,
    })
}
