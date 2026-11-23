//! Optional paired pre-DLAA readings, taken from the same primary view as the receiver.
use super::{HdrPhases, receiver_depth};
use crate::{config::lighting::RasterShadowFilter, rtgi::Published};
use bevy::core_pipeline::prepass::ViewPrepassTextures;
use bevy::pbr::{LightProbesBuffer, LightProbesUniform, ViewLightProbesUniformOffset};
use bevy::render::render_resource::ShaderType;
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
        view::{ExtractedView, RetainedViewEntity, ViewDepthStencilTexture, ViewTarget},
    },
};

pub(super) const INPUT_BYTES: u64 = 16;
pub(super) const OUTPUT_BYTES: u64 = 64;
pub(super) const SHADER: &str = include_str!("hdr.wgsl");

pub(super) const PROBE_INPUT_BYTES: u64 = 96;
pub(super) const PROBE_PIXEL_BYTES: usize = 112;
pub(super) const PROBE_SHADER: &str = include_str!("hdr_probe.wgsl");

#[derive(Resource, Default)]
pub(crate) struct DeferredProbeReadback;

pub(super) struct ProbeBindings {
    pub gbuffer: wgpu::TextureView,
    pub pass_id: wgpu::TextureView,
    pub atlas: wgpu::TextureView,
    pub sampler: wgpu::Sampler,
    pub uniforms: wgpu::Buffer,
    pub offset: u64,
}

impl ProbeBindings {
    pub(super) fn uniform_binding(&self) -> wgpu::BindingResource<'_> {
        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer: &self.uniforms,
            offset: self.offset,
            size: Some(LightProbesUniform::min_size()),
        })
    }
    fn new(
        prepass: &ViewPrepassTextures,
        image: &GpuImage,
        extent: wgpu::Extent3d,
        uniforms: &LightProbesBuffer,
        offset: &ViewLightProbesUniformOffset,
    ) -> Option<Self> {
        let attachment = |attachment: &bevy::render::texture::ColorAttachment, format| {
            let t = &attachment.texture.texture;
            (t.format() == format
                && t.size() == extent
                && t.sample_count() == 1
                && t.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING))
            .then(|| (*attachment.texture.default_view).clone())
        };
        Some(Self {
            gbuffer: attachment(prepass.deferred.as_ref()?, wgpu::TextureFormat::Rgba32Uint)?,
            pass_id: attachment(
                prepass.deferred_lighting_pass_id.as_ref()?,
                wgpu::TextureFormat::R8Uint,
            )?,
            uniforms: (**uniforms.buffer()?).clone(),
            offset: u64::from(**offset),
            atlas: (*image.texture_view).clone(),
            sampler: (*image.sampler).clone(),
        })
    }
}

#[derive(SystemParam)]
pub(super) struct HdrInputs<'w, 's> {
    frame: Res<'w, FrameCount>,
    deferred_probe: Option<Res<'w, DeferredProbeReadback>>,
    uniforms: Option<Res<'w, LightProbesBuffer>>,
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
            Option<&'static ViewLightProbesUniformOffset>,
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
    pub bindings: Option<ProbeBindings>,
    probe: Option<ViewCoverageProbe>,
    phase_gate: Option<(HdrPhases, u64, u128)>,
}

impl HdrInputs<'_, '_> {
    pub(super) fn raster_shadow_filter(
        &self,
        view: RetainedViewEntity,
    ) -> Option<RasterShadowFilter> {
        let key = self.keys.as_deref()?.get(&view)?;
        let filter = key.intersection(MeshPipelineKey::SHADOW_FILTER_METHOD_RESERVED_BITS);
        if filter == MeshPipelineKey::SHADOW_FILTER_METHOD_GAUSSIAN {
            Some(RasterShadowFilter::Gaussian)
        } else if filter == MeshPipelineKey::SHADOW_FILTER_METHOD_HARDWARE_2X2 {
            Some(RasterShadowFilter::Hardware2x2)
        } else {
            None
        }
    }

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
        prepass: Option<&ViewPrepassTextures>,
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
        let (camera, probes, group, offset) = self
            .views
            .get(render_eye)
            .map_err(|_| "missing_extracted_camera")?;
        if !camera.hdr {
            return Err("camera_is_not_hdr");
        }
        let mut bindings = None;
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
                let image = self.images.as_deref().and_then(|images| images.get(atlas));
                let texture = image.map(|i| i.texture.id());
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
                if self.deferred_probe.is_some()
                    && status == "active_view_probe"
                    && probes.is_some_and(|p| p.binding_index_to_textures.as_slice() == [atlas])
                {
                    // A single active atlas also proves the sampler chosen by Bevy for the view.
                    bindings = (|| {
                        ProbeBindings::new(
                            prepass?,
                            image?,
                            color.size(),
                            self.uniforms.as_deref()?,
                            offset?,
                        )
                    })();
                }
                (
                    format!(
                        "volume_identity={status} generation={generation} probe={entity:?} atlas={atlas:?} probe_intensity={intensity:?} texture={texture:?} slot={slot:?} view_binding_array_group={binding:?} irradiance_layout={layout}"
                    ),
                    probe,
                    self.phases
                        .as_deref()
                        .filter(|_| {
                            status == "active_view_probe"
                                && (self.deferred_probe.is_none() || bindings.is_some())
                        })
                        .map(|gate| (gate.clone(), generation, gate.elapsed_us())),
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
            bindings,
            probe,
            phase_gate,
        })
    }
}

impl HdrCapture {
    pub(super) fn current_after(&self, previous: u64) -> bool {
        self.phase_gate
            .as_ref()
            .is_some_and(|(_, generation, _)| *generation > previous)
    }

    pub(super) fn defer_duplicate(&self) -> bool {
        self.phase_gate
            .as_ref()
            .is_some_and(|(gate, generation, _)| gate.defer_duplicate(*generation, self.jitter))
    }

    pub(super) fn control_bytes(&self) -> [u8; 8] {
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&self.pixels[1].x.to_le_bytes());
        bytes[4..].copy_from_slice(&self.pixels[1].y.to_le_bytes());
        bytes
    }

    pub(super) fn probe_input(&self, world_from_clip: Mat4) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(PROBE_INPUT_BYTES as usize - 16);
        for v in world_from_clip.to_cols_array().into_iter().chain([
            self.viewport_min.x as f32,
            self.viewport_min.y as f32,
            self.size.x as f32,
            self.size.y as f32,
        ]) {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes
    }

    pub(super) fn report(
        &self,
        id: u64,
        bytes: &[u8],
        world_from_clip: Mat4,
        require_opaque_pair: bool,
    ) -> Option<(f32, Option<f32>)> {
        let completed_us = self.phase_gate.as_ref().map(|(gate, ..)| gate.elapsed_us());
        let mut receiver = None;
        let mut valid_pair = true;
        let mut opaque_pair = true;
        for (i, pixel) in self.pixels.iter().copied().enumerate() {
            let stride = if self.bindings.is_some() {
                PROBE_PIXEL_BYTES
            } else {
                32
            };
            let row = bytes.get(i * stride..(i + 1) * stride)?;
            let values = decode_pixel(row, 0)?;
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
            let matched_opaque = status == "matched_opaque_depth";
            opaque_pair &= matched_opaque;
            valid_pair &= matched_opaque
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
            if self.bindings.is_some() {
                let word =
                    |offset: usize| u32::from_le_bytes(row[offset..offset + 4].try_into().unwrap());
                let rgba = |offset| {
                    std::array::from_fn::<_, 4, _>(|k| f32::from_bits(word(offset + 4 * k)))
                };
                let pass_id = word(24);
                let gain = f32::from_bits(word(28));
                let gbuffer = std::array::from_fn::<_, 4, _>(|k| word(32 + 4 * k));
                let normal = rgba(48);
                let lobes = [rgba(64), rgba(80), rgba(96)];
                valid_pair &= self.probe.is_some_and(|p| p.intensity == gain)
                    && deferred_sample_ready(pass_id, normal, &lobes);
                info!(
                    "viewport_hdr_probe id={id} frame={} role={role} pass_id={pass_id} gain={gain} gbuffer={gbuffer:?} normal={normal:?} lobes={lobes:?}",
                    self.frame
                );
            }
            if i == 0 {
                receiver = valid_depth(main).map(|main| (main, valid_depth(prepass)));
            }
        }
        if valid_pair && let Some((gate, generation, encode_us)) = &self.phase_gate {
            info!(
                "viewport_hdr timing id={id} frame={} generation={generation} jitter={:?} encode_us={encode_us} completed_us={}",
                self.frame,
                self.jitter,
                completed_us.unwrap()
            );
            gate.record(*generation, self.jitter);
        }
        receiver.filter(|_| !require_opaque_pair || opaque_pair)
    }
}

fn deferred_sample_ready(pass_id: u32, normal: [f32; 4], lobes: &[[f32; 4]; 3]) -> bool {
    let [x, y, z, weight] = normal;
    pass_id == 1
        && ((x * x + y * y + z * z) - 1.).abs() < 1e-4
        && (0.0..=1.0).contains(&weight)
        && lobes
            .iter()
            .all(|l| l.iter().all(|v| v.is_finite()) && (0.0..=1.0).contains(&l[3]))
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
    use super::{decode_pixel, deferred_sample_ready};

    #[test]
    fn deferred_phase_requires_a_written_surface_and_live_atlas() {
        let outside = [0., 0., 1., 0.];
        let mut lobes = [[0.; 4]; 3]; // Black donors and zero coverage are valid.
        assert!(!deferred_sample_ready(0, outside, &lobes));
        assert!(!deferred_sample_ready(1, [0.; 4], &lobes));
        assert!(deferred_sample_ready(1, outside, &lobes));
        lobes[0][3] = -1.;
        assert!(!deferred_sample_ready(1, outside, &lobes));
    }

    #[test]
    fn fixture_requires_valid_hdr_and_opaque_depth_for_both_pixels() {
        let capture = HdrCapture {
            eye: Entity::PLACEHOLDER,
            frame: 42,
            exposure: 1.0,
            jitter: None,
            eye_position: Vec3::ZERO,
            eye_rotation: Quat::IDENTITY,
            viewport_min: UVec2::ZERO,
            size: UVec2::splat(2),
            pixels: [UVec2::ZERO, UVec2::ONE],
            identity: String::new(),
            bindings: None,
            probe: None,
            phase_gate: None,
        };
        let samples = |control_depth: f32, control_prepass: f32, control_rgb: f32| {
            let mut bytes = [0; 64];
            for (row, values) in bytes.chunks_exact_mut(32).zip([
                [1., 0.5, 0.25, 1., 0.8, 0.8],
                [control_rgb, 0.125, 2., 1., control_depth, control_prepass],
            ]) {
                for (channel, value) in row.chunks_exact_mut(4).zip(values) {
                    channel.copy_from_slice(&value.to_le_bytes());
                }
            }
            bytes
        };
        for invalid in [samples(0.5, 0.7, 0.1), samples(0.5, 0.5, f32::NAN)] {
            assert!(capture.report(1, &invalid, Mat4::IDENTITY, true).is_none());
            assert!(capture.report(1, &invalid, Mat4::IDENTITY, false).is_some());
        }
        assert!(
            capture
                .report(1, &samples(0.5, 0.5, 0.1), Mat4::IDENTITY, true)
                .is_some()
        );
    }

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
