//! One-shot diagnostic of the published ambient visibility before material shading.

use std::sync::{Arc, Mutex};

use bevy_ecs::{entity::Entity, resource::Resource};
use bevy_render::{
    render_resource::{
        BufferDescriptor, BufferUsages, MapMode, TexelCopyBufferInfo, TexelCopyBufferLayout,
        Texture, TextureFormat,
    },
    renderer::{RenderContext, RenderDevice},
    view::ExtractedView,
};

/// An opt-in raw visibility request shared by the app and render worlds.
#[derive(Clone, Default, Resource)]
pub struct ScreenSpaceAmbientOcclusionReadback(Arc<Mutex<Readback>>);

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
    /// Request the next successfully resolved visibility image for this camera.
    pub fn request(&self, camera: Entity, mesh_frame: u64) -> bool {
        let mut state = self.0.lock().expect("AO readback lock");
        if !matches!(*state, Readback::Idle) {
            return false;
        }
        *state = Readback::Requested { camera, mesh_frame };
        true
    }

    /// Consume the completed request, including any staging or mapping error.
    pub fn take(&self) -> Option<Result<ScreenSpaceAmbientOcclusionImage, String>> {
        let mut state = self.0.lock().expect("AO readback lock");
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
        ctx: &mut RenderContext,
    ) {
        let mesh_frame = {
            let mut state = self.0.lock().expect("AO readback lock");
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
        let row_bytes = (extent.width * bytes_per_texel) as usize;
        let row_pitch = RenderDevice::align_copy_bytes_per_row(row_bytes);
        let size = row_pitch as u64 * u64::from(extent.height);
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
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            TexelCopyBufferInfo {
                buffer: &staging,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row_pitch as u32),
                    rows_per_image: None,
                },
            },
            extent,
        );
        let mapped = staging.clone();
        let readback = self.clone();
        encoder.map_buffer_on_submit(&staging, MapMode::Read, .., move |status| {
            let result = status.map_err(|error| error.to_string()).and_then(|()| {
                let range = mapped.slice(..).get_mapped_range();
                let bytes = range.map_err(|error| error.to_string()).map(|range| {
                    let mut bytes = Vec::with_capacity(row_bytes * extent.height as usize);
                    for row in range.chunks_exact(row_pitch) {
                        bytes.extend_from_slice(&row[..row_bytes]);
                    }
                    bytes
                });
                mapped.unmap();
                bytes.map(|bytes| ScreenSpaceAmbientOcclusionImage {
                    width: extent.width,
                    height: extent.height,
                    bytes_per_texel,
                    render_frame,
                    mesh_frame,
                    bytes,
                })
            });
            readback.finish(result);
        });
    }

    fn finish(&self, result: Result<ScreenSpaceAmbientOcclusionImage, String>) {
        *self.0.lock().expect("AO readback lock") = Readback::Complete(result);
    }
}
