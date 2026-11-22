//! Native proof of the shared editor action and the runtime quality profile.
use super::{Action, apply_action, observe};
use crate::{
    Pilot, SceneIndex,
    config::{
        lighting::{AppliedContactShadows, LightingSettings, VolumetricFogObservation},
        quality::{Observation, PROFILE_KEY, Preset, QualityProfile},
    },
    editor::{Editor, publish_record},
    environment::AuthoredShadows,
    render::{
        MainEye,
        lighting::{EffectiveLighting, LightingSupport},
        viewport_depth::{self, ViewportDepth},
    },
    stream::Stream,
};
use bevy::{
    app::AppExit, diagnostic::FrameCount, ecs::system::SystemParam, light::CascadeShadowConfig,
    pbr::ScreenSpaceAmbientOcclusion, prelude::*, render::renderer::RenderAdapter,
    transform::TransformSystems,
};
use serde::Serialize;
use std::{
    error::Error,
    fs,
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};

const CONTACT_STEPS: u32 = 21;

pub(crate) fn install(app: &mut App, directory: PathBuf, edit: bool) -> Result<(), Box<dyn Error>> {
    let world = app.world();
    let index = &world.resource::<SceneIndex>().0;
    if index.id != "portal-lab" || index.spawn.space != "courtyard" {
        return Err("lighting profile route requires the Portal Lab courtyard spawn".into());
    }
    if world.resource::<QualityProfile>().explicit_config {
        return Err("lighting profile route requires quality from the mounted profile".into());
    }
    if edit {
        let editor = world
            .get_resource::<Editor>()
            .ok_or("--lighting-profile-edit requires --editor")?;
        if editor.directory.read_dir()?.next().transpose()?.is_some() {
            return Err("lighting profile edit requires a fresh editor directory".into());
        }
    }
    let output = directory.join("lighting-profile-proof.json");
    if output.exists() {
        return Err("lighting profile route requires a new proof file".into());
    }
    viewport_depth::install(app);
    app.insert_resource(Route {
        output,
        edit,
        started: Instant::now(),
        pending: None,
        frames: Vec::new(),
        stale_observation_omitted: false,
    })
    .add_systems(PostUpdate, record.after(TransformSystems::Propagate));
    Ok(())
}

#[derive(Resource)]
pub(crate) struct Route {
    output: PathBuf,
    edit: bool,
    started: Instant,
    pending: Option<PendingSample>,
    frames: Vec<SubmittedFrame>,
    stale_observation_omitted: bool,
}

struct PendingSample {
    request: u64,
    main_frame: u32,
    camera: Entity,
    sun_entity: Entity,
    room_revision: u64,
    state: ViewState,
}

#[derive(PartialEq, Serialize)]
struct ViewState {
    base: Preset,
    custom: bool,
    requested: LightingSettings,
    applied: Observation,
    contact_shadow_light: bool,
    sun: RoomSun,
}

#[derive(PartialEq, Serialize)]
struct RoomSun {
    direction: [f32; 3],
    srgb: [f32; 3],
    lux: f32,
    authored_shadows: bool,
    raster_shadows: bool,
    cascade_bounds_meters: Vec<f32>,
}

#[derive(Serialize)]
struct SubmittedFrame {
    state: ViewState,
    request: u64,
    requested_main_frame: u32,
    completed_main_frame: u32,
    opaque_depth: f32,
}

#[derive(Serialize)]
struct Receipt<'a> {
    pid: u32,
    adapter: String,
    backend: String,
    driver: String,
    vendor: u32,
    device: u32,
    ambient_occlusion_supported: bool,
    stale_observation_omitted: bool,
    frames: &'a [SubmittedFrame],
}

#[derive(SystemParam)]
struct Inputs<'w, 's> {
    editor: Option<Res<'w, Editor>>,
    profile: ResMut<'w, QualityProfile>,
    requested: ResMut<'w, LightingSettings>,
    fog: Option<Res<'w, VolumetricFogObservation>>,
    support: Res<'w, LightingSupport>,
    adapter: Res<'w, RenderAdapter>,
    pilot: Res<'w, Pilot>,
    stream: Res<'w, Stream>,
    depth: ResMut<'w, ViewportDepth>,
    frame: Res<'w, FrameCount>,
    cameras: Query<
        'w,
        's,
        (
            Entity,
            &'static Camera,
            &'static Msaa,
            &'static EffectiveLighting,
            Option<&'static ScreenSpaceAmbientOcclusion>,
        ),
        With<MainEye>,
    >,
    suns: Query<
        'w,
        's,
        (
            &'static GlobalTransform,
            &'static DirectionalLight,
            &'static AuthoredShadows,
            &'static CascadeShadowConfig,
        ),
    >,
}

fn record(mut route: ResMut<Route>, mut inputs: Inputs, mut exit: MessageWriter<AppExit>) {
    match route.step(&mut inputs) {
        Ok(false) => {}
        Ok(true) => {
            exit.write(AppExit::Success);
        }
        Err(error) => {
            error!("lighting profile proof: {error}");
            exit.write(AppExit::error());
        }
    }
}

impl Route {
    fn step(&mut self, inputs: &mut Inputs<'_, '_>) -> Result<bool, Box<dyn Error>> {
        if self.started.elapsed() > Duration::from_secs(25) {
            return Err("timed out waiting for a submitted main-eye lighting profile frame".into());
        }
        let Ok((camera, view, msaa, effective, ao)) = inputs.cameras.single() else {
            return Ok(false);
        };
        let Some(viewport) = view.physical_viewport_size() else {
            return Ok(false);
        };
        let Some(sun_entity) = inputs.stream.room_sun(&inputs.pilot.space) else {
            return Ok(false);
        };
        let Ok((transform, light, authored, cascades)) = inputs.suns.get(sun_entity) else {
            return Ok(false);
        };
        let requested_contact = inputs.requested.contact_shadows;
        let expected_contact = if requested_contact.enabled {
            AppliedContactShadows::Enabled(requested_contact)
        } else {
            AppliedContactShadows::Disabled
        };
        if effective.applied.contact_shadows != expected_contact {
            return Ok(false);
        }
        let srgb = light.color.to_srgba();
        let state = ViewState {
            base: inputs.profile.base,
            custom: *inputs.requested != inputs.profile.baseline(),
            requested: *inputs.requested,
            applied: observe(view, msaa, effective, ao, inputs.fog.as_deref().copied()),
            contact_shadow_light: light.contact_shadows_enabled,
            sun: RoomSun {
                direction: transform.forward().to_array(),
                srgb: [srgb.red, srgb.green, srgb.blue],
                lux: light.illuminance,
                authored_shadows: authored.0,
                raster_shadows: light.shadow_maps_enabled,
                cascade_bounds_meters: cascades.bounds.clone(),
            },
        };
        let room_revision = inputs.stream.room_revision(&inputs.pilot.space);
        let Some(pending) = self.pending.as_ref() else {
            // The registered courtyard floor occupies this lower central pixel.
            let pixel = UVec2::new(viewport.x / 2, viewport.y * 5 / 6);
            let request = inputs.depth.submit(camera, pixel);
            self.pending = Some(PendingSample {
                request,
                main_frame: inputs.frame.0,
                camera,
                sun_entity,
                room_revision,
                state,
            });
            return Ok(false);
        };
        if pending.camera != camera
            || pending.sun_entity != sun_entity
            || pending.room_revision != room_revision
            || pending.state != state
        {
            inputs.depth.clear();
            self.pending = None;
            return Ok(false);
        }
        let Some(result) = inputs.depth.take_result() else {
            return Ok(false);
        };
        let pending = self.pending.take().expect("current depth request");
        let Some(opaque_depth) = result.depth.filter(|&depth| depth > 0.0) else {
            return Ok(false);
        };
        if result.id != pending.request {
            return Ok(false);
        }
        self.frames.push(SubmittedFrame {
            state,
            request: pending.request,
            requested_main_frame: pending.main_frame,
            completed_main_frame: inputs.frame.0,
            opaque_depth,
        });

        if self.edit {
            let editor = inputs
                .editor
                .as_ref()
                .ok_or("missing lighting profile editor")?;
            let current = self.frames.last().expect("submitted proof frame");
            let directory = editor.directory.as_path();
            let observation = Some(current.state.applied);
            let mut draft = inputs.profile.settings_for(Preset::Balanced);
            let base = Preset::Balanced;
            draft.contact_shadows.linear_steps = CONTACT_STEPS;
            let action = apply_action(
                &mut inputs.profile,
                &mut inputs.requested,
                base,
                draft,
                Some((directory, observation)),
            )?;
            if action != Some(Action::Saved) {
                return Err("lighting profile editor action did not save".into());
            }
            if self.frames.len() == 1 {
                let written: serde_json::Value =
                    serde_json::from_slice(&fs::read(directory.join(PROFILE_KEY))?)?;
                self.stale_observation_omitted = written.get("last_applied").is_none();
                if !self.stale_observation_omitted {
                    return Err("same-action save recorded pre-edit camera state".into());
                }
                return Ok(false);
            }
            if self.frames[0].state.sun != current.state.sun {
                return Err("changing quality modified the applied authored sun".into());
            }
        }

        let adapter = inputs.adapter.get_info();
        let receipt = Receipt {
            pid: std::process::id(),
            adapter: adapter.name,
            backend: format!("{:?}", adapter.backend),
            driver: adapter.driver,
            vendor: adapter.vendor,
            device: adapter.device,
            ambient_occlusion_supported: matches!(
                *inputs.support,
                LightingSupport::Device {
                    ambient_occlusion: true
                }
            ),
            stale_observation_omitted: self.stale_observation_omitted,
            frames: &self.frames,
        };
        publish_record(&self.output, |writer| {
            serde_json::to_writer_pretty(&mut *writer, &receipt)?;
            writer.write_all(b"\n")?;
            Ok(())
        })?;
        Ok(true)
    }
}
