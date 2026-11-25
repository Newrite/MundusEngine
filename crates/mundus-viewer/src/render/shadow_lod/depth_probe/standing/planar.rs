//! Bounded readback of the ordinary water export and the composited receiver in one command buffer.
use crate::render::shadow_lod::Candidates;
use bevy::{
    camera::MainPassResolutionOverride,
    core_pipeline::{Core3d, Core3dSystems},
    diagnostic::FrameCount,
    pbr::{
        ExtractedDirectionalLight, LightEntity, PlanarBinding, PlanarWaterCapture,
        PlanarWaterReceiver, ShadowOverlayView, SnapshotTexture, ViewLightEntities,
        ViewShadowBindings, linked_planar_camera,
    },
    prelude::*,
    render::{
        RenderApp,
        camera::{ExtractedCamera, TemporalJitter},
        renderer::{RenderContext, ViewQuery},
        view::{ExtractedView, ViewTarget},
    },
};
use bevy_water::water::material::StandardWaterMaterial;
use serde_json::{Value, json};
use std::{fs::OpenOptions, path::PathBuf};

const EDGE: u32 = 32;
// One row of 32 RGBA16F texels is exactly one WebGPU copy row alignment.
const ROW_BYTES: u32 = EDGE * 8;
const CROP_BYTES: u64 = ROW_BYTES as u64 * EDGE as u64;

#[derive(Resource)]
pub(super) struct Capture {
    path: PathBuf,
    control: bool,
    sample: Option<Sample>,
}

#[derive(Clone, Copy)]
struct Sample {
    frame: u32,
    flight_row: u64,
    mesh_frame: u64,
    water: Vec3,
    control: Vec3,
}

impl Capture {
    pub(super) fn request(
        &mut self,
        frame: u32,
        flight_row: u64,
        mesh_frame: u64,
        water: [f32; 3],
        control: [f32; 3],
    ) {
        self.sample = Some(Sample {
            frame,
            flight_row,
            mesh_frame,
            water: water.into(),
            control: control.into(),
        });
    }
}

pub(super) fn install(app: &mut App) {
    let Some(path) = std::env::var_os("MUNDUS_C3_PLANAR_OPTICS") else {
        return;
    };
    let control =
        std::env::var_os("MUNDUS_C3_PLANAR_OPTICS_CONTROL").as_deref() == Some("1".as_ref());
    app.world_mut()
        .resource_mut::<crate::environment::EnvironmentControls>()
        .scripted_seconds = Some(0.);
    if control {
        app.add_systems(
            PostUpdate,
            disable_planar_sampling.before(bevy::asset::AssetEventSystems),
        );
    }
    app.sub_app_mut(RenderApp)
        .insert_resource(Capture {
            path: path.into(),
            control,
            sample: None,
        })
        .add_systems(
            Core3d,
            capture
                .after(Core3dSystems::MainPass)
                .before(Core3dSystems::EarlyPostProcess),
        );
}

// Keep the mirror, its shadow ownership and its export running in the control.
// Only the stock receiver material's planar sampling specialization changes.
fn disable_planar_sampling(
    surfaces: Query<&MeshMaterial3d<StandardWaterMaterial>>,
    mut materials: ResMut<Assets<StandardWaterMaterial>>,
) {
    for handle in &surfaces {
        if materials
            .get(handle)
            .is_some_and(|m| m.extension.planar_reflections)
            && let Some(mut m) = materials.get_mut(handle)
        {
            m.extension.planar_reflections = false;
        }
    }
}

struct Optics {
    clip: Mat4,
    viewport: UVec4,
    pose: Mat4,
    exposure: f32,
    jitter: Option<[f32; 2]>,
}

impl Optics {
    fn current(world: &World, entity: Entity) -> Option<Self> {
        let view = world.get::<ExtractedView>(entity)?;
        let camera = world.get::<ExtractedCamera>(entity)?;
        if !camera.hdr || !camera.exposure.is_finite() || camera.exposure <= 0. {
            return None;
        }
        let pose = view.world_from_view.to_matrix();
        let mut viewport = view.viewport;
        if let Some(size) = world.get::<MainPassResolutionOverride>(entity) {
            viewport.z = size.0.x;
            viewport.w = size.0.y;
        }
        let jitter = world.get::<TemporalJitter>(entity);
        let clip = if let Some(jitter) = jitter {
            let mut projection = view.clip_from_view;
            jitter.jitter_projection(&mut projection, viewport.zw().as_vec2());
            projection * pose.inverse()
        } else {
            view.clip_from_world
                .unwrap_or_else(|| view.clip_from_view * pose.inverse())
        };
        (clip.is_finite() && pose.is_finite()).then_some(Self {
            clip,
            viewport,
            pose,
            exposure: camera.exposure,
            jitter: jitter.map(|j| j.offset.to_array()),
        })
    }

    fn origin(&self, point: Vec3, texture: &wgpu::Texture) -> Option<UVec2> {
        let p = self.clip * point.extend(1.);
        if !p.is_finite() || p.w <= 0. {
            return None;
        }
        // The mirror shader projects the point on the water plane for its first tap.
        // Only w and XY determine the address of that tap with the oblique near plane.
        let uv = p.xy() / p.w * Vec2::new(0.5, -0.5) + Vec2::splat(0.5);
        let size = self.viewport.zw();
        if !uv.cmpge(Vec2::ZERO).all()
            || !uv.cmplt(Vec2::ONE).all()
            || !size.cmpge(UVec2::splat(EDGE)).all()
        {
            return None;
        }
        let center = (uv * size.as_vec2()).as_uvec2();
        let origin = self.viewport.xy()
            + (center.max(UVec2::splat(EDGE / 2)) - UVec2::splat(EDGE / 2))
                .min(size - UVec2::splat(EDGE));
        let end = origin + UVec2::splat(EDGE);
        (end.x <= texture.width() && end.y <= texture.height()).then_some(origin)
    }

    fn receipt(&self) -> Value {
        json!({"viewport":self.viewport.to_array(),"world_from_view":self.pose.to_cols_array(),
            "clip_from_world":self.clip.to_cols_array(),"exposure":self.exposure,"jitter":self.jitter})
    }
}

fn c3(world: &World, camera: Entity, sun: Entity) -> Option<ShadowOverlayView> {
    let bindings = world.get::<ViewShadowBindings>(camera)?;
    let mut matches = world
        .get::<ViewLightEntities>(camera)?
        .lights
        .iter()
        .filter_map(|&id| {
            let stamp = ShadowOverlayView::current(world, id)?;
            (stamp.retained.main_entity.id() == sun
                && stamp.retained.subview_index == 3
                && stamp.stock_texture == bindings.directional_light_depth_texture.id())
            .then_some(stamp)
        });
    let result = matches.next()?;
    matches.next().is_none().then_some(result)
}

fn shadow_receipt(stamp: &ShadowOverlayView) -> Value {
    json!({"render_view":format!("{:?}",stamp.view),"retained_eye_bits":stamp.retained.auxiliary_entity.map(|e| e.id().to_bits()),
       "layer":stamp.layer,"texture":format!("{:?}",stamp.stock_texture),"clip_from_world_bits":stamp.clip_from_world,
       "light_index":stamp.light_index,"size":stamp.size})
}

fn capture(
    world: &World,
    eye: ViewQuery<(Entity, &ExtractedView, &ViewTarget)>,
    mirrors: Query<(Entity, &PlanarWaterCapture, &SnapshotTexture)>,
    request: Res<Capture>,
    candidates: Res<Candidates>,
    frame: Res<FrameCount>,
    mut done: Local<bool>,
    mut ctx: RenderContext,
) {
    let Some(sample) = request.sample.filter(|s| s.frame == frame.0 && !*done) else {
        return;
    };
    let Some((main, sun)) = candidates.camera_sun else {
        return;
    };
    let (eye, eye_view, target) = eye.into_inner();
    if eye_view.retained_view_entity.main_entity.id() != main
        || eye_view.retained_view_entity.auxiliary_entity.is_some()
    {
        return;
    }
    *done = true;
    let result = (|| {
        let (mirror, marker, snapshot) = mirrors
            .single()
            .map_err(|_| "missing_unique_mirror_snapshot")?;
        let link = marker.0;
        let bound = world.get::<PlanarBinding>(eye).ok_or("no_planar_binding")?;
        if link.eye != main
            || world
                .get::<PlanarWaterReceiver>(eye)
                .is_none_or(|r| r.0 != link)
            || !linked_planar_camera(world, eye, mirror)
            || !bound.references_export(link, snapshot)
        {
            return Err("reciprocal_export_mismatch");
        }
        if (sample.water.y - link.plane_height).abs() > 0.01 {
            return Err("fixture_point_off_water_plane");
        }
        let primary = c3(world, eye, sun).ok_or("no_main_c3")?;
        let donor = c3(world, mirror, sun).ok_or("no_mirror_c3")?;
        if primary
            .retained
            .auxiliary_entity
            .is_none_or(|id| id.id() != main)
            || donor.retained.auxiliary_entity.is_none_or(|id| {
                id.id()
                    != if donor.view == primary.view {
                        main
                    } else {
                        link.mirror
                    }
            })
        {
            return Err("wrong_c3_owner");
        }
        let Some(LightEntity::Directional { light_entity, .. }) =
            world.get::<LightEntity>(donor.view)
        else {
            return Err("missing_sun");
        };
        let light = world
            .get::<ExtractedDirectionalLight>(*light_entity)
            .ok_or("missing_sun")?;
        let mirror_map = light
            .cascades
            .get(&mirror)
            .and_then(|c| c.get(3))
            .ok_or("no_mirror_projection")?;
        if donor.clip_from_world != mirror_map.clip_from_world.to_cols_array().map(f32::to_bits)
            || !light.shadow_maps_enabled
            || light.cascade_shadow_config.bounds.len() != 4
        {
            return Err("c3_projection_or_splits");
        }
        let main_optics = Optics::current(world, eye).ok_or("invalid_main_optics")?;
        let mirror_optics = Optics::current(world, mirror).ok_or("invalid_mirror_optics")?;
        let hdr = target.main_texture();
        let export = snapshot.texture();
        if [hdr, export].iter().any(|tex| {
            tex.format() != wgpu::TextureFormat::Rgba16Float
                || tex.sample_count() != 1
                || !tex.usage().contains(wgpu::TextureUsages::COPY_SRC)
        }) {
            return Err("unsupported_hdr_copy");
        }
        let crops = [
            (
                export,
                mirror_optics
                    .origin(sample.water, export)
                    .ok_or("mirror_crop_outside")?,
            ),
            (
                hdr,
                main_optics
                    .origin(sample.water, hdr)
                    .ok_or("water_crop_outside")?,
            ),
            (
                hdr,
                main_optics
                    .origin(sample.control, hdr)
                    .ok_or("control_crop_outside")?,
            ),
        ];
        let delta = crops[1].1.max(crops[2].1) - crops[1].1.min(crops[2].1);
        if delta.x < EDGE && delta.y < EDGE {
            return Err("water_and_control_overlap");
        }
        let mut receipt = json!({"version":1, "frame":sample.frame,"flight_row":sample.flight_row,"mesh_frame":sample.mesh_frame,
            "material_planar_control":request.control, "wave_seconds":0.0,"eye":format!("{eye:?}"),"mirror":format!("{mirror:?}"),
            "eye_bits":main.to_bits(),"mirror_bits":link.mirror.to_bits(),"revision":link.revision,"plane_y":link.plane_height,
            "sun_bits":sun.to_bits(),"sun_rays":(light.transform.rotation() * Vec3::NEG_Z).to_array(),
            "splits":light.cascade_shadow_config.bounds,"export_texture":format!("{:?}",export.id()),
            "main_hdr_texture":format!("{:?}",hdr.id()),"shared_owner":primary.view == donor.view,
            "main_shadow":shadow_receipt(&primary),"mirror_shadow":shadow_receipt(&donor),"main":main_optics.receipt(),
            "mirror_optics":mirror_optics.receipt(),"water_world":sample.water.to_array(),"control_world":sample.control.to_array(),
            "edge":EDGE,"origins":crops.map(|(_,p)| p.to_array())});
        let buffer = ctx
            .render_device()
            .wgpu_device()
            .create_buffer(&wgpu::BufferDescriptor {
                label: Some("standing C3 planar optics"),
                size: CROP_BYTES * 3,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
        let encoder = ctx.command_encoder();
        for (i, (tex, origin)) in crops.into_iter().enumerate() {
            let mut copy = tex.as_image_copy();
            copy.origin = wgpu::Origin3d {
                x: origin.x,
                y: origin.y,
                z: 0,
            };
            encoder.copy_texture_to_buffer(
                copy,
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: i as u64 * CROP_BYTES,
                        bytes_per_row: Some(ROW_BYTES),
                        rows_per_image: Some(EDGE),
                    },
                },
                wgpu::Extent3d {
                    width: EDGE,
                    height: EDGE,
                    depth_or_array_layers: 1,
                },
            );
        }
        let path = request.path.clone();
        let mapped = buffer.clone();
        encoder.map_buffer_on_submit(&buffer, wgpu::MapMode::Read, .., move |status| {
            let saved = (|| -> Result<(), Box<dyn std::error::Error>> {
                status?;
                let bytes = mapped.slice(..).get_mapped_range()?;
                for (name, crop) in ["export_rgba16f", "water_rgba16f", "control_rgba16f"]
                    .into_iter()
                    .zip(bytes.chunks_exact(CROP_BYTES as usize))
                {
                    let words: Vec<_> = crop
                        .chunks_exact(2)
                        .map(|p| u16::from_le_bytes([p[0], p[1]]))
                        .collect();
                    receipt[name] = json!(words);
                }
                drop(bytes);
                mapped.unmap();
                serde_json::to_writer(
                    OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(&path)?,
                    &receipt,
                )?;
                Ok(())
            })();
            match saved {
                Ok(()) => info!(
                    frame = sample.frame,
                    ?path,
                    "planar C3 optics readback saved"
                ),
                Err(e) => error!(frame=sample.frame, %e, ?path, "planar C3 optics readback failed"),
            }
        });
        Ok(())
    })();
    if let Err(reason) = result {
        warn!(frame = sample.frame, reason, "planar C3 optics unavailable");
    }
}
