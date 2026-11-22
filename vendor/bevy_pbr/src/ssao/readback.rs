//! One-shot diagnostic of the published ambient visibility before material shading.

use std::sync::{Arc, Mutex};

use bevy_ecs::{entity::Entity, resource::Resource};
use bevy_render::{
    render_resource::{
        BufferDescriptor, BufferUsages, Extent3d, MapMode, TexelCopyBufferInfo,
        TexelCopyBufferLayout, Texture, TextureFormat,
    },
    renderer::{RenderContext, RenderDevice},
    view::ExtractedView,
};

/// An opt-in raw visibility request shared by the app and render worlds.
#[derive(Clone, Default, Resource)]
pub struct ScreenSpaceAmbientOcclusionReadback {
    state: Arc<Mutex<Readback>>,
    guides: bool,
}

/// One submitted visibility image, tightly packed in target-viewport pixel order.
pub struct ScreenSpaceAmbientOcclusionImage {
    pub width: u32,
    pub height: u32,
    pub bytes_per_texel: u32,
    /// Bevy's extracted frame count for the visibility generation.
    pub render_frame: u32,
    /// Caller-supplied settled geometry generation that identifies the request.
    pub mesh_frame: u64,
    pub bytes: Vec<u8>,
    /// Optional depth, RGB10 normals and RG32Uint half samples, tightly packed
    /// in that order. The first two planes have the visibility pixel extent.
    pub guides: Option<Vec<u8>>,
}

pub(super) struct GuideTextures<'a> {
    pub depth: &'a Texture,
    pub normals: &'a Texture,
    pub half_samples: &'a Texture,
}

struct CopyRegion {
    extent: Extent3d,
    row_bytes: usize,
    row_pitch: usize,
    offset: usize,
}

impl CopyRegion {
    fn padded_size(&self) -> usize {
        self.row_pitch * self.extent.height as usize
    }
}

#[derive(Default)]
enum Readback {
    #[default]
    Idle,
    Requested {
        camera: Entity,
        mesh_frame: u64,
    },
    Mapping,
    Complete(Result<ScreenSpaceAmbientOcclusionImage, String>),
    Taken,
}

impl ScreenSpaceAmbientOcclusionReadback {
    /// Include the actual reconstruction inputs when capturing half-resolution AO.
    pub fn with_guides(mut self) -> Self {
        self.guides = true;
        self
    }

    pub(super) fn guides_enabled(&self) -> bool {
        self.guides
    }

    /// Request the next successfully resolved visibility image for this camera.
    pub fn request(&self, camera: Entity, mesh_frame: u64) -> bool {
        let mut state = self.state.lock().expect("AO readback lock");
        if !matches!(*state, Readback::Idle) {
            return false;
        }
        *state = Readback::Requested { camera, mesh_frame };
        true
    }

    /// Consume the completed request, including any staging or mapping error.
    pub fn take(&self) -> Option<Result<ScreenSpaceAmbientOcclusionImage, String>> {
        let mut state = self.state.lock().expect("AO readback lock");
        if !matches!(*state, Readback::Complete(_)) {
            return None;
        }
        let Readback::Complete(result) = std::mem::replace(&mut *state, Readback::Taken) else {
            unreachable!();
        };
        Some(result)
    }

    pub(super) fn capture(
        &self,
        view: &ExtractedView,
        render_frame: u32,
        texture: &Texture,
        guides: Option<GuideTextures<'_>>,
        ctx: &mut RenderContext,
    ) {
        let mesh_frame = {
            let mut state = self.state.lock().expect("AO readback lock");
            let Readback::Requested { camera, mesh_frame } = *state else {
                return;
            };
            if view.retained_view_entity.main_entity.id() != camera
                || view.retained_view_entity.auxiliary_entity.is_some()
                || view.retained_view_entity.subview_index != 0
            {
                return;
            }
            *state = Readback::Mapping;
            mesh_frame
        };

        let bytes_per_texel = match texture.format() {
            TextureFormat::R16Float => 2,
            TextureFormat::R32Float => 4,
            format => {
                self.finish(Err(format!("unsupported AO visibility format {format:?}")));
                return;
            }
        };
        let extent = texture.size();
        let extra = guides.map(|guides| {
            [
                (guides.depth, bytes_per_texel),
                (guides.normals, 4),
                (guides.half_samples, 8),
            ]
        });
        let textures: Vec<_> = std::iter::once((texture, bytes_per_texel))
            .chain(extra.into_iter().flatten())
            .collect();
        let mut offset = 0;
        let regions: Vec<_> = textures
            .iter()
            .map(|(texture, texel_size)| {
                let extent = texture.size();
                let row_bytes = (extent.width * texel_size) as usize;
                let region = CopyRegion {
                    extent,
                    row_bytes,
                    row_pitch: RenderDevice::align_copy_bytes_per_row(row_bytes),
                    offset,
                };
                offset += region.padded_size();
                region
            })
            .collect();
        let size = offset as u64;
        let device = ctx.render_device();
        if size > device.limits().max_buffer_size {
            self.finish(Err(format!("AO readback buffer limit for {size} bytes")));
            return;
        }
        let staging = device.create_buffer(&BufferDescriptor {
            label: Some("AO diagnostic readback"),
            size,
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let encoder = ctx.command_encoder();
        for ((texture, _), region) in textures.into_iter().zip(&regions) {
            encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                TexelCopyBufferInfo {
                    buffer: &staging,
                    layout: TexelCopyBufferLayout {
                        offset: region.offset as u64,
                        bytes_per_row: Some(region.row_pitch as u32),
                        rows_per_image: None,
                    },
                },
                region.extent,
            );
        }
        let mapped = staging.clone();
        let readback = self.clone();
        encoder.map_buffer_on_submit(&staging, MapMode::Read, .., move |status| {
            let result = status.map_err(|error| error.to_string()).and_then(|()| {
                let range = mapped.slice(..).get_mapped_range();
                let data = range.map_err(|error| error.to_string()).map(|range| {
                    let append = |bytes: &mut Vec<u8>, region: &CopyRegion| {
                        for row in range[region.offset..region.offset + region.padded_size()]
                            .chunks_exact(region.row_pitch)
                        {
                            bytes.extend_from_slice(&row[..region.row_bytes]);
                        }
                    };
                    let mut bytes = Vec::new();
                    append(&mut bytes, &regions[0]);
                    let guides = (regions.len() > 1).then(|| {
                        let mut bytes = Vec::new();
                        for region in &regions[1..] {
                            append(&mut bytes, region);
                        }
                        bytes
                    });
                    ScreenSpaceAmbientOcclusionImage {
                        width: extent.width,
                        height: extent.height,
                        bytes_per_texel,
                        render_frame,
                        mesh_frame,
                        bytes,
                        guides,
                    }
                });
                mapped.unmap();
                data
            });
            readback.finish(result);
        });
    }

    fn finish(&self, result: Result<ScreenSpaceAmbientOcclusionImage, String>) {
        *self.state.lock().expect("AO readback lock") = Readback::Complete(result);
    }
}
