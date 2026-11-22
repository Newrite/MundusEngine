//! Optional paired pre-DLAA readings, taken from the same primary view as the receiver.
use super::{HdrPhases, receiver_depth};
use crate::rtgi::Published;
use bevy::{
    diagnostic::FrameCount,
    ecs::system::SystemParam,
    light::IrradianceVolume,
    pbr::{
        MeshPipelineKey, MeshViewBindGroup, RenderViewLightProbes, ViewCoverageProbe, ViewKeyCache,
    },
    prelude::*,
    render::{
        camera::{ExtractedCamera, TemporalJitter},
        render_asset::RenderAssets,
        texture::GpuImage,
        view::{ExtractedView, ViewDepthStencilTexture, ViewTarget},
    },
};

pub(super) const INPUT_BYTES: u64 = 16;
pub(super) const OUTPUT_BYTES: u64 = 64;
pub(super) const SHADER: &str = include_str!("hdr.wgsl");

#[derive(SystemParam)]
pub(super) struct HdrInputs<'w, 's> {
    frame: Res<'w, FrameCount>,
    phases: Option<Res<'w, HdrPhases>>,
    published: Option<Res<'w, Published>>,
    images: Option<Res<'w, RenderAssets<GpuImage>>>,
    keys: Option<Res<'w, ViewKeyCache>>,
    views: Query<
        'w,
        's,
        (
            &'static ExtractedCamera,
            Option<&'static RenderViewLightProbes<IrradianceVolume>>,
            Option<&'static MeshViewBindGroup>,
        ),
    >,
}

pub(super) struct HdrCapture {
    eye: Entity,
    frame: u32,
    exposure: f32,
    jitter: Option<Vec2>,
    eye_position: Vec3,
    eye_rotation: Quat,
    viewport_min: UVec2,
    size: UVec2,
    pixels: [UVec2; 2],
    identity: String,
    probe: Option<ViewCoverageProbe>,
    phase_gate: Option<(HdrPhases, u64)>,
}

impl HdrInputs<'_, '_> {
    pub(super) fn capture(
        &self,
        eye: Entity,
        render_eye: Entity,
        view: &ExtractedView,
        depth: &ViewDepthStencilTexture,
        target: &ViewTarget,
        size: UVec2,
        inside: UVec2,
        control: UVec2,
        jitter: Option<&TemporalJitter>,
    ) -> Result<HdrCapture, &'static str> {
        let origin = view.viewport.xy();
        if inside == control
            || !control.cmpge(origin).all()
            || !(control - origin).cmplt(size).all()
        {
            return Err("control_outside_viewport_or_same_pixel");
        }
        let color = target.main_texture();
        if color.format() != wgpu::TextureFormat::Rgba16Float {
            return Err("non_rgba16float_color");
        }
        if color.size() != depth.texture().size()
            || color.dimension() != wgpu::TextureDimension::D2
            || color.depth_or_array_layers() != 1
            || control.x >= color.width()
            || control.y >= color.height()
        {
            return Err("attachment_extent");
        }
        if color.sample_count() != 1
            || !color.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)
        {
            return Err("attachment_samples_or_usage");
        }
        let (camera, probes, group) = self
            .views
            .get(render_eye)
            .map_err(|_| "missing_extracted_camera")?;
        if !camera.hdr {
            return Err("camera_is_not_hdr");
        }
        let (identity, probe, phase_gate) = match self
            .published
            .as_deref()
            .and_then(|p| p.diagnostic_volume(eye))
        {
            None => (
                "volume_identity=no_current_publication".to_owned(),
                None,
                None,
            ),
            Some((generation, entity, atlas)) => {
                let probe = probes.and_then(|p| p.active_coverage_probe(entity.into(), atlas));
                let slot = probe.map(|p| p.binding);
                let intensity = probe.map(|p| p.intensity);
                let texture = self
                    .images
                    .as_deref()
                    .and_then(|images| images.get(atlas))
                    .map(|i| i.texture.id());
                let binding = group.map(|g| g.binding_array.id());
                let layout = self
                    .keys
                    .as_deref()
                    .and_then(|keys| keys.get(&view.retained_view_entity))
                    .is_some_and(|key| key.contains(MeshPipelineKey::IRRADIANCE_VOLUME));
                let status = if slot.is_some() && texture.is_some() && binding.is_some() && layout {
                    "active_view_probe"
                } else {
                    "view_binding_unconfirmed"
                };
                (
                    format!(
                        "volume_identity={status} generation={generation} probe={entity:?} atlas={atlas:?} probe_intensity={intensity:?} texture={texture:?} slot={slot:?} view_binding_array_group={binding:?} irradiance_layout={layout}"
                    ),
                    probe,
                    self.phases
                        .as_deref()
                        .filter(|_| status == "active_view_probe")
                        .map(|gate| (gate.clone(), generation)),
                )
            }
        };
        Ok(HdrCapture {
            eye,
            frame: self.frame.0,
            exposure: camera.exposure,
            jitter: jitter.map(|j| j.offset),
            eye_position: view.world_from_view.translation(),
            eye_rotation: view.world_from_view.rotation(),
            viewport_min: origin,
            size,
            pixels: [inside, control],
            identity,
            probe,
            phase_gate,
        })
    }
}

impl HdrCapture {
    pub(super) fn defer_duplicate(&self) -> bool {
        self.phase_gate
            .as_ref()
            .is_some_and(|(gate, generation)| gate.defer_duplicate(*generation, self.jitter))
    }

    pub(super) fn control_bytes(&self) -> [u8; 8] {
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&self.pixels[1].x.to_le_bytes());
        bytes[4..].copy_from_slice(&self.pixels[1].y.to_le_bytes());
        bytes
    }

    pub(super) fn report(
        &self,
        id: u64,
        bytes: &[u8],
        world_from_clip: Mat4,
    ) -> Option<(f32, Option<f32>)> {
        let mut receiver = None;
        let mut valid_pair = true;
        for (i, pixel) in self.pixels.iter().copied().enumerate() {
            let values = decode_pixel(bytes, i)?;
            let [r, g, b, a, main, prepass] = values;
            let valid_depth = |z: f32| (0.0..=1.0).contains(&z).then_some(z);
            let depth = receiver_depth(valid_depth(main), valid_depth(prepass));
            let world = depth.and_then(|z| {
                super::opaque_world(world_from_clip, self.viewport_min, self.size, pixel, z)
            });
            let boundary_weight = self
                .probe
                .zip(world)
                .map(|(p, point)| p.boundary_weight(point));
            let role = ["receiver", "control"][i];
            let status = if ![r, g, b, a].iter().all(|v| v.is_finite()) {
                "invalid_color"
            } else if valid_depth(main).is_none() || valid_depth(prepass).is_none() {
                "invalid_depth"
            } else if world.is_none() {
                "no_matching_opaque_depth"
            } else {
                "matched_opaque_depth"
            };
            valid_pair &= status == "matched_opaque_depth"
                && boundary_weight.is_some_and(|w| if i == 0 { w > 0. } else { w == 0. });
            info!(
                "viewport_hdr id={id} frame={} eye={:?} role={role} status={status} pixel={pixel:?} viewport_min={:?} size={:?} eye_position={:?} eye_rotation={:?} jitter={:?} exposure={} main={main} prepass={prepass} opaque_world={world:?} boundary_weight={boundary_weight:?} scene_linear_rgba={:?} {}",
                self.frame,
                self.eye,
                self.viewport_min,
                self.size,
                self.eye_position,
                self.eye_rotation,
                self.jitter,
                self.exposure,
                [r, g, b, a],
                self.identity
            );
            if i == 0 {
                receiver = valid_depth(main).map(|main| (main, valid_depth(prepass)));
            }
        }
        if valid_pair && let Some((gate, generation)) = &self.phase_gate {
            gate.record(*generation, self.jitter);
        }
        receiver
    }
}

/// WGSL storage stride is 32 bytes. Color starts at zero, depth pair at 16.
fn decode_pixel(bytes: &[u8], index: usize) -> Option<[f32; 6]> {
    let row = bytes.get(index.checked_mul(32)?..)?.get(..24)?;
    let mut values = [0.; 6];
    for (value, part) in values.iter_mut().zip(row.chunks_exact(4)) {
        *value = f32::from_le_bytes(part.try_into().ok()?);
    }
    Some(values)
}

#[cfg(test)]
mod tests {
    use super::decode_pixel;

    #[test]
    fn receiver_and_control_keep_separate_colors_and_depths() {
        let mut bytes = [0xff; 64];
        let rows = [
            [0.001, 0.25, 0.5, 1., 0.8, 0.8],
            [0.007, 0.125, 2., 1., 0.7, 0.5],
        ];
        for (row, data) in bytes.chunks_exact_mut(32).zip(rows) {
            for (channel, value) in row.chunks_exact_mut(4).zip(data) {
                channel.copy_from_slice(&f32::to_le_bytes(value));
            }
        }
        assert_eq!(decode_pixel(&bytes, 0), Some(rows[0]));
        assert_eq!(decode_pixel(&bytes, 1), Some(rows[1]));
        assert_eq!(decode_pixel(&bytes[..55], 1), None);
    }
}
