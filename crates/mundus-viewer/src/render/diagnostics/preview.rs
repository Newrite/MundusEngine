use bevy::{
    image::ImageSampler,
    render::render_resource::{Extent3d, TextureDimension, TextureFormat},
};
use bevy_egui::{EguiContexts, EguiTextureHandle, egui};

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Viewport {
    pub eye: Entity,
    pub target: UVec2,
    pub rect: URect,
    pub scale: u32,
}

impl Viewport {
    pub(super) fn from_camera(eye: Entity, camera: &Camera, scale: f32) -> Option<Self> {
        if !camera.is_active || !scale.is_finite() || scale <= 0. {
            return None;
        }
        let target = camera.physical_target_size()?;
        let rect = camera.physical_viewport_rect()?;
        (rect.size().min_element() != 0 && rect.max.cmple(target).all()).then_some(Self {
            eye,
            target,
            rect,
            scale: scale.to_bits(),
        })
    }

    pub(super) fn points(self) -> egui::Rect {
        let scale = f32::from_bits(self.scale);
        let point = |pixel: UVec2| {
            let point = pixel.as_vec2() / scale;
            egui::pos2(point.x, point.y)
        };
        egui::Rect::from_min_max(point(self.rect.min), point(self.rect.max))
    }

    pub(super) fn matches_frame(self, camera: &CameraAtFrame) -> bool {
        self.matches(
            Entity::from_bits(camera.entity),
            camera.target_size.into(),
            UVec2::from_array(camera.viewport_origin)
                .extend(camera.viewport_size[0])
                .extend(camera.viewport_size[1]),
        )
    }

    pub(super) fn matches(self, eye: Entity, target: UVec2, viewport: UVec4) -> bool {
        self.eye == eye
            && self.target == target
            && self.rect.min == viewport.xy()
            && self.rect.size() == viewport.zw()
    }
}

#[derive(Clone)]
pub(super) struct Request {
    pub generation: u64,
    pub viewport: Viewport,
    pub depth_range: DepthRange,
    pub pixel: Option<UVec2>,
    pub shadow: Option<producers::ShadowKey>,
    pub outputs: Vec<(Mode, Target)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Target {
    pub image: AssetId<Image>,
    pub user_texture: u64,
}

pub(super) fn full_readback(mode: Mode) -> bool {
    mode.geometry().is_some_and(|mode| mode.selected())
}

pub(super) struct Texture {
    pub image: Handle<Image>,
    user_texture: u64,
}

impl Texture {
    pub(super) fn new(
        size: UVec2,
        images: &mut Assets<Image>,
        contexts: &mut EguiContexts,
    ) -> Self {
        let mut image = Image::new_uninit(
            Extent3d {
                width: size.x,
                height: size.y,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            TextureFormat::Rgba8Unorm,
            default(),
        );
        image.texture_descriptor.label = Some("mundus.editor.diagnostic_preview");
        image.texture_descriptor.usage = TextureUsages::STORAGE_BINDING
            | TextureUsages::TEXTURE_BINDING
            | TextureUsages::COPY_DST;
        image.texture_descriptor.view_formats = &[TextureFormat::Rgba8UnormSrgb];
        image.texture_view_descriptor = Some(wgpu::TextureViewDescriptor {
            format: Some(TextureFormat::Rgba8UnormSrgb),
            usage: Some(TextureUsages::TEXTURE_BINDING),
            ..default()
        });
        image.sampler = ImageSampler::nearest();
        let image = images.add(image);
        let egui::TextureId::User(user_texture) =
            contexts.add_image(EguiTextureHandle::Weak(image.id()))
        else {
            unreachable!("Bevy image has an egui user texture ID")
        };
        Self {
            image,
            user_texture,
        }
    }

    #[cfg(test)]
    pub(super) fn test(index: usize) -> Self {
        Self {
            image: Handle::default(),
            user_texture: index as u64,
        }
    }

    pub(super) fn id(&self) -> egui::TextureId {
        egui::TextureId::User(self.user_texture)
    }

    pub(super) fn target(&self) -> Target {
        Target {
            image: self.image.id(),
            user_texture: self.user_texture,
        }
    }
}
