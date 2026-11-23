//! Native proof of the shared editor action and the runtime quality profile.
use super::{Action, apply_action, observe};
use crate::{
    Pilot, SceneIndex,
    config::{
        lighting::{
            AppliedContactShadows, LightingSettings, RasterShadowFilter, VolumetricFogObservation,
        },
        quality::{Observation, PROFILE_KEY, Preset, QualityProfile},
    },
    editor::{Editor, publish_record},
    environment::{self, AuthoredShadows},
    render::{
        MainEye,
        lighting::{EffectiveLighting, LightingSupport},
        viewport_depth::{self, ViewportDepth},
    },
    stream::{ResidentSun, Stream},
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
const EDITED_DIRECTION: [f32; 3] = [0.2, -0.9, -0.35];
const EDITED_LUX: f32 = 73_000.;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Observe,
    QualityEdit,
    SunEdit,
}

pub(crate) fn install(app: &mut App, directory: PathBuf, mode: Mode) -> Result<(), Box<dyn Error>> {
    let world = app.world();
    let index = &world.resource::<SceneIndex>().0;
    if index.id != "portal-lab" || index.spawn.space != "courtyard" {
        return Err("lighting profile route requires the Portal Lab courtyard spawn".into());
    }
    if world.resource::<QualityProfile>().explicit_config {
        return Err("lighting profile route requires quality from the mounted profile".into());
    }
    if mode != Mode::Observe {
        let editor = world
            .get_resource::<Editor>()
            .ok_or("lighting proof edits require --editor")?;
        if mode == Mode::QualityEdit && editor.directory.read_dir()?.next().transpose()?.is_some() {
            return Err("lighting profile edit requires a fresh editor directory".into());
        }
        if mode == Mode::SunEdit && editor.directory.join(mundus_world::USER_LAYER_KEY).exists() {
            return Err("authored sun edit proof requires a fresh world edit layer".into());
        }
    }
    let output = directory.join("lighting-profile-proof.json");
    if output.exists() {
        return Err("lighting profile route requires a new proof file".into());
    }
    viewport_depth::install(app);
    app.insert_resource(Route {
        output,
        mode,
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
    mode: Mode,
    started: Instant,
    pending: Option<PendingSample>,
    frames: Vec<SubmittedFrame>,
    stale_observation_omitted: bool,
}

struct PendingSample {
    request: u64,
    main_frame: u32,
    camera: Entity,
    room: ResidentSun,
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
    submitted_render_frame: u32,
    rendered_raster_shadow_filter: RasterShadowFilter,
    camera_entity: u64,
    room_root: u64,
    sun_entity: u64,
    placement_revision: u64,
    sun_revision: u64,
    opaque_depth: f32,
    floor_world: [f32; 3],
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
    world_edits_saved: bool,
    frames: &'a [SubmittedFrame],
}

#[derive(SystemParam)]
struct Inputs<'w, 's> {
    editor: Option<ResMut<'w, Editor>>,
    index: ResMut<'w, SceneIndex>,
    profile: ResMut<'w, QualityProfile>,
    requested: ResMut<'w, LightingSettings>,
    fog: Option<Res<'w, VolumetricFogObservation>>,
    support: Res<'w, LightingSupport>,
    adapter: Res<'w, RenderAdapter>,
    pilot: Res<'w, Pilot>,
    stream: ResMut<'w, Stream>,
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
        if self.mode == Mode::SunEdit && self.frames.len() == 4 {
            let editor = inputs
                .editor
                .as_mut()
                .ok_or("missing authored sun editor")?;
            if !editor.request_or_poll_save()? {
                return Ok(false);
            }
            return self.publish(inputs);
        }
        let Some(frame) = self.next_frame(inputs) else {
            return Ok(false);
        };
        self.frames.push(frame);
        match self.mode {
            Mode::Observe => {}
            Mode::QualityEdit => {
                if !self.edit_quality(inputs)? {
                    return Ok(false);
                }
            }
            Mode::SunEdit => {
                self.edit_sun(inputs)?;
                return Ok(false);
            }
        }
        self.publish(inputs)
    }

    fn next_frame(&mut self, inputs: &mut Inputs<'_, '_>) -> Option<SubmittedFrame> {
        let (camera, view, msaa, effective, ao) = inputs.cameras.single().ok()?;
        let viewport = view.physical_viewport_size()?;
        let room = inputs.stream.resident_sun(&inputs.pilot.space)?;
        let (transform, light, authored, cascades) = inputs.suns.get(room.light).ok()?;
        let direction = transform.forward().to_array();
        if self.mode == Mode::SunEdit {
            let sun = inputs
                .editor
                .as_ref()?
                .world
                .scene(&inputs.pilot.space)?
                .sun?;
            let expected = environment::sun_transform(&sun).forward();
            if !Vec3::from_array(direction).abs_diff_eq(*expected, 1e-6)
                || light.illuminance.to_bits() != sun.illuminance.to_bits()
            {
                return None;
            }
        }
        let requested_contact = inputs.requested.contact_shadows;
        let expected_contact = if requested_contact.enabled {
            AppliedContactShadows::Enabled(requested_contact)
        } else {
            AppliedContactShadows::Disabled
        };
        if effective.applied.contact_shadows != expected_contact
            || inputs
                .requested
                .raster_shadow_filter
                .is_some_and(|filter| effective.applied.raster_shadow_filter != Some(filter))
        {
            return None;
        }
        let srgb = light.color.to_srgba();
        let state = ViewState {
            base: inputs.profile.base,
            custom: *inputs.requested != inputs.profile.baseline(),
            requested: *inputs.requested,
            applied: observe(view, msaa, effective, ao, inputs.fog.as_deref().copied()),
            contact_shadow_light: light.contact_shadows_enabled,
            sun: RoomSun {
                direction,
                srgb: [srgb.red, srgb.green, srgb.blue],
                lux: light.illuminance,
                authored_shadows: authored.0,
                raster_shadows: light.shadow_maps_enabled,
                cascade_bounds_meters: cascades.bounds.clone(),
            },
        };
        let Some(pending) = self.pending.as_ref() else {
            // The registered courtyard floor occupies this lower central pixel.
            let pixel = UVec2::new(viewport.x / 2, viewport.y * 5 / 6);
            let request = inputs.depth.submit(camera, pixel);
            self.pending = Some(PendingSample {
                request,
                main_frame: inputs.frame.0,
                camera,
                room,
                state,
            });
            return None;
        };
        if pending.camera != camera || pending.room != room || pending.state != state {
            inputs.depth.clear();
            self.pending = None;
            return None;
        }
        let result = inputs.depth.take_result()?;
        let pending = self.pending.take().expect("current depth request");
        let opaque_depth = result.depth.filter(|&depth| depth > 0.0)?;
        let submitted_render_frame = result.submitted_render_frame?;
        let rendered_raster_shadow_filter = result.raster_shadow_filter?;
        let floor_world = result.world?;
        if result.id != pending.request
            || pending.state.applied.camera.raster_shadow_filter
                != Some(rendered_raster_shadow_filter)
        {
            return None;
        }
        Some(SubmittedFrame {
            state,
            request: pending.request,
            requested_main_frame: pending.main_frame,
            completed_main_frame: inputs.frame.0,
            submitted_render_frame,
            rendered_raster_shadow_filter,
            camera_entity: camera.to_bits(),
            room_root: room.root.to_bits(),
            sun_entity: room.light.to_bits(),
            placement_revision: room.placement_revision,
            sun_revision: room.sun_revision,
            opaque_depth,
            floor_world: floor_world.to_array(),
        })
    }

    fn edit_quality(&mut self, inputs: &mut Inputs<'_, '_>) -> Result<bool, Box<dyn Error>> {
        let editor = inputs
            .editor
            .as_ref()
            .ok_or("missing lighting profile editor")?;
        let current = self.frames.last().expect("submitted proof frame");
        if self.frames[0].state.sun != current.state.sun {
            return Err("changing quality modified the applied authored sun".into());
        }
        if self.frames.len() == 3 {
            if current.state.custom || current.state.requested != inputs.profile.baseline() {
                return Err("live preset reset did not restore the baseline".into());
            }
            return Ok(true);
        }
        let directory = editor.directory.as_path();
        let observation = Some(current.state.applied);
        let mut draft = inputs.profile.settings_for(Preset::Balanced);
        let base = Preset::Balanced;
        draft.contact_shadows.linear_steps = CONTACT_STEPS;
        draft.raster_shadow_filter = Some(RasterShadowFilter::Hardware2x2);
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
        let reset = inputs.profile.baseline();
        if apply_action(
            &mut inputs.profile,
            &mut inputs.requested,
            base,
            reset,
            None,
        )? != Some(Action::Edited)
        {
            return Err("lighting profile editor action did not reset".into());
        }
        Ok(false)
    }

    fn edit_sun(&self, inputs: &mut Inputs<'_, '_>) -> Result<(), Box<dyn Error>> {
        let first = &self.frames[0];
        let current = self.frames.last().expect("submitted sun frame");
        if current.camera_entity != first.camera_entity
            || current.room_root != first.room_root
            || current.sun_entity != first.sun_entity
            || current.placement_revision != first.placement_revision
            || current.opaque_depth.to_bits() != first.opaque_depth.to_bits()
        {
            return Err("sun edit changed the room, placement, or submitted floor depth".into());
        }
        if self.frames.len() > 1 {
            let previous = &self.frames[self.frames.len() - 2];
            if current.sun_revision <= previous.sun_revision
                || current.submitted_render_frame <= previous.submitted_render_frame
            {
                return Err(
                    "sun edit did not produce a newer resident and submitted generation".into(),
                );
            }
        }
        let editor = inputs
            .editor
            .as_mut()
            .ok_or("missing authored sun editor")?;
        let changed = match self.frames.len() {
            1 => {
                let result =
                    editor
                        .world
                        .set_sun(&inputs.pilot.space, EDITED_DIRECTION, EDITED_LUX);
                editor.feedback(result, &mut inputs.index, &mut inputs.stream)
            }
            2 => editor.undo(&mut inputs.index, &mut inputs.stream),
            3 => editor.redo(&mut inputs.index, &mut inputs.stream),
            4 => {
                editor.request_save();
                return Ok(());
            }
            _ => return Err("unexpected authored sun proof stage".into()),
        };
        if !changed {
            return Err("authored sun editor command did not apply".into());
        }
        Ok(())
    }

    fn publish(&self, inputs: &Inputs<'_, '_>) -> Result<bool, Box<dyn Error>> {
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
            world_edits_saved: self.mode == Mode::SunEdit,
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
