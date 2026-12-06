mod gpu_timing;
use gpu_timing::gpu_pass_ms;
mod fixture;
pub(crate) mod material_witness;
mod render_graph;
pub(crate) use fixture::Fixture;

use std::{
    error::Error,
    fs::File,
    io::{Cursor, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bevy::{
    app::AppExit,
    camera::{Camera, Exposure},
    diagnostic::DiagnosticsStore,
    ecs::system::SystemParam,
    pbr::{ScreenSpaceAmbientOcclusionImage, ScreenSpaceAmbientOcclusionReadback},
    prelude::*,
    render::{
        RenderApp, diagnostic::RenderDiagnosticsPlugin, view::screenshot::ScreenshotCaptured,
    },
};

use crate::{
    Pilot, editor::viewport_pick::ScriptedPicks, environment::EnvironmentControls,
    frame_budget::StreamingPhase, geometry::MeshStream, main_view::MainViewOutput, render::MainEye,
    route::contains_pixel_variation, stream::Stream, terrain, texture::TextureStream,
};

const SETTLED_FRAMES: u8 = 4;
const TIMEOUT: Duration = Duration::from_secs(30);

/// Count consecutive Updates with all the visual capture dependencies confirmed.
pub(crate) fn settled_for_capture(frames: &mut u8, ready: bool) -> bool {
    if !ready {
        *frames = 0;
        return false;
    }
    *frames = frames.saturating_add(1).min(SETTLED_FRAMES);
    *frames == SETTLED_FRAMES
}

#[derive(Clone, Copy)]
pub(crate) enum RayWait {
    Result,
    BoundVolume,
}

#[derive(Resource)]
pub(crate) struct SpawnCapture {
    path: PathBuf,
    wait_for_terrain: bool,
    wait_for_ray: Option<RayWait>,
    wait_for_sun_fog: bool,
    ambient_occlusion: Option<ScreenSpaceAmbientOcclusionReadback>,
    started: Instant,
    progress: Progress,
    complete: Arc<AtomicBool>,
}

enum Progress {
    Settling(u8),
    Capturing(u64),
    Finished,
}

pub(crate) fn install(
    app: &mut App,
    path: PathBuf,
    capture_ao: bool,
    wait_for_terrain: bool,
    wait_for_ray: Option<RayWait>,
    wait_for_sun_fog: bool,
    fixture: Option<Fixture>,
) -> Arc<AtomicBool> {
    if matches!(wait_for_ray, Some(RayWait::BoundVolume))
        && let Some(count) = crate::rtgi::capture_phase_count(app)
    {
        let phases = crate::render::viewport_depth::HdrPhases::new(count);
        app.insert_resource(phases.clone());
        app.sub_app_mut(bevy::render::RenderApp)
            .insert_resource(phases);
    }
    if wait_for_sun_fog && !app.is_plugin_added::<RenderDiagnosticsPlugin>() {
        app.add_plugins(RenderDiagnosticsPlugin);
    }
    if let Some(spec) = fixture {
        if spec.needs_hdr() {
            crate::render::viewport_depth::install(app);
        }
        app.insert_resource(fixture::Run::new(spec))
            .add_systems(Update, fixture::drive_motion.before(crate::portal::advance));
    }
    let complete = Arc::new(AtomicBool::new(false));
    let ambient_occlusion = capture_ao.then(|| {
        let mut readback = ScreenSpaceAmbientOcclusionReadback::default();
        if std::env::var("MUNDUS_CAPTURE_AO_GUIDES").as_deref() == Ok("1") {
            readback = readback.with_guides();
        }
        app.sub_app_mut(RenderApp).insert_resource(readback.clone());
        readback
    });
    app.insert_resource(SpawnCapture {
        path,
        wait_for_terrain,
        wait_for_ray,
        wait_for_sun_fog,
        ambient_occlusion,
        started: Instant::now(),
        progress: Progress::Settling(0),
        complete: complete.clone(),
    })
    .add_systems(Update, request_capture.after(terrain::update));
    if !capture_ao && std::env::var("MUNDUS_CAPTURE_RENDER_GRAPH").as_deref() == Ok("1") {
        render_graph::install(app);
    }
    complete
}

#[derive(SystemParam)]
struct CaptureStreams<'w, 's> {
    environment: Res<'w, EnvironmentControls>,
    stream: Res<'w, Stream>,
    textures: Res<'w, TextureStream>,
    meshes: Res<'w, MeshStream>,
    terrain: Res<'w, terrain::TerrainStream>,
    ray: Option<Res<'w, crate::rtgi::Published>>,
    skin_pose: Option<Res<'w, crate::rtgi::SkinPoseProbe>>,
    phases: Option<Res<'w, crate::render::viewport_depth::HdrPhases>>,
    diagnostics: Option<Res<'w, DiagnosticsStore>>,
    fixture: Option<ResMut<'w, fixture::Run>>,
    viewport: Option<ResMut<'w, crate::render::viewport_depth::ViewportDepth>>,
    material_witness: material_witness::Sources<'w, 's>,
    scripted_picks: Option<ResMut<'w, ScriptedPicks>>,
    outline: Option<Res<'w, crate::render::selection_outline::SelectionOutline>>,
    editor_proof: Option<Res<'w, crate::editor::mod_target::proof::Proof>>,
    output: Res<'w, MainViewOutput>,
    phase: Option<Res<'w, StreamingPhase>>,
}

fn request_capture(
    mut commands: Commands,
    mut capture: ResMut<SpawnCapture>,
    pilot: Res<Pilot>,
    camera: Single<(Entity, &Camera, &GlobalTransform, &Exposure), With<MainEye>>,
    mut streams: CaptureStreams,
    mut ready_schema_sample: Local<Option<(u64, u64)>>,
    #[cfg(feature = "dlaa")] dlaa: Query<(), With<bevy::anti_alias::dlss::Dlss>>,
    mut exit: MessageWriter<AppExit>,
) {
    if matches!(capture.progress, Progress::Finished) {
        return;
    }
    if let Some(picks) = &mut streams.scripted_picks {
        picks.pause();
    }
    let awaiting_first_image = matches!(*streams.output, MainViewOutput::Image { .. })
        && streams
            .phase
            .as_deref()
            .is_some_and(|phase| phase.is_initial_loading());
    if capture.started.elapsed() >= TIMEOUT {
        let space = &pilot.space;
        let eye = Vec3::from_array(pilot.pose.translation);
        let terrain = capture
            .wait_for_terrain
            .then(|| streams.terrain.startup_coverage(space, eye));
        error!(
            %space,
            ?eye,
            requested_frame = ?capture.requested_frame(),
            awaiting_first_image,
            waiting_for_pick = ?streams.scripted_picks.as_deref().and_then(ScriptedPicks::waiting_for),
            room_ready = streams.stream.ready(space),
            textures_settled = streams.textures.settled(),
            meshes_settled = streams.meshes.settled(),
            terrain_ready = !capture.wait_for_terrain || streams.terrain.spawn_capture_ready(space, eye),
            terrain_settled = streams.terrain.settled(),
            ?terrain,
            "spawn capture timed out: {}",
            capture.path.display(),
        );
        capture.progress = Progress::Finished;
        exit.write(AppExit::error());
        return;
    }
    if capture.requested_frame().is_some() {
        if let Some(result) = capture
            .ambient_occlusion
            .as_ref()
            .and_then(|readback| readback.take())
        {
            match result.and_then(|image| capture.receive_ao(image).map_err(|e| e.to_string())) {
                Ok(()) => exit.write(AppExit::Success),
                Err(error) => {
                    error!("AO visibility capture failed: {error}");
                    exit.write(AppExit::error())
                }
            };
        }
        return;
    }
    // A screenshot temporarily redirects the final pass. Let held Game startup
    // certify its own image before asking that pass to write a capture.
    if awaiting_first_image {
        return;
    }
    let CaptureStreams {
        environment,
        stream,
        textures,
        meshes,
        terrain,
        ray,
        skin_pose,
        phases,
        diagnostics,
        mut fixture,
        mut viewport,
        material_witness,
        mut scripted_picks,
        outline,
        editor_proof,
        ..
    } = streams;
    let wait_for_terrain = capture.wait_for_terrain;
    let ray_ready = capture.ray_ready(ray.as_deref())
        && phases.is_none_or(|phases| {
            ray.as_ref()
                .and_then(|r| r.bound_generation())
                .is_some_and(|g| phases.ready(g))
        });
    let wait_for_sun_fog = capture.wait_for_sun_fog;
    let sun_fog_ms = if wait_for_sun_fog {
        diagnostics
            .as_deref()
            .and_then(|store| gpu_pass_ms(store, "/sun_volumetric_fog/elapsed_gpu"))
    } else {
        None
    };
    let Progress::Settling(frames) = &mut capture.progress else {
        return;
    };
    let ready = stream.ready(&pilot.space)
        && ray_ready
        && skin_pose.is_none_or(|probe| probe.ready)
        && (!wait_for_sun_fog || sun_fog_ms.is_some())
        && textures.settled()
        && meshes.settled()
        && (!wait_for_terrain
            || terrain.spawn_capture_ready(&pilot.space, Vec3::from_array(pilot.pose.translation)));
    if fixture
        .as_ref()
        .is_some_and(|run| !run.material_placements().is_empty())
    {
        if ready {
            ready_schema_sample
                .get_or_insert_with(|| (meshes.frame(), mundus_records::schema_access_count()));
        } else {
            *ready_schema_sample = None;
        }
    }
    if !settled_for_capture(frames, ready) {
        if let Some(fixture) = &mut fixture {
            fixture.reset_settling();
        }
        return;
    }
    #[cfg(feature = "dlaa")]
    if !dlaa.is_empty() {
        let Some(ms) = diagnostics
            .as_deref()
            .and_then(|store| gpu_pass_ms(store, "/dlss_super_resolution/elapsed_gpu"))
        else {
            *frames = SETTLED_FRAMES - 1;
            return;
        };
        info!("spawn capture confirmed native DLAA GPU pass {ms} ms");
    }
    if let Some(ms) = sun_fog_ms {
        info!("spawn capture confirmed native sun volumetric fog GPU span {ms} ms");
    }
    if wait_for_terrain {
        let coverage =
            terrain.startup_coverage(&pilot.space, Vec3::from_array(pilot.pose.translation));
        let (_, fine) = terrain.counts(&pilot.space);
        let grass = terrain.grass(&pilot.space);
        info!(
            "spawn capture terrain ready space={} near={}/{} overview_owners={} fine={fine} grass_fields={} grass_map_bytes={} grass_covered_texels={}",
            pilot.space,
            coverage.near_confirmed,
            coverage.near_required,
            coverage.overview.confirmed_owners,
            grass.fields,
            grass.map_bytes,
            grass.covered_texels,
        );
    }
    let frame = meshes.frame();
    let (eye, camera, pose, exposure) = *camera;
    let fixture_witness = if let Some(fixture) = &mut fixture {
        let Some(settled) = fixture.settled(&pilot) else {
            return;
        };
        match fixture.hdr_ready(eye, camera, pose, viewport.as_deref_mut()) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                error!("spawn fixture: {error}");
                exit.write(AppExit::error());
                return;
            }
        }
        let requested = fixture.material_placements();
        let bindings = if requested.is_empty() {
            None
        } else {
            let Some(bindings) = material_witness::bindings(
                requested,
                &pilot.space,
                &stream,
                &textures,
                &material_witness,
            ) else {
                return;
            };
            Some(bindings)
        };
        Some((settled, bindings))
    } else {
        None
    };
    if let Some(picks) = &mut scripted_picks {
        match picks.allow() {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                error!("spawn capture viewport picking failed: {error}");
                capture.progress = Progress::Finished;
                exit.write(AppExit::error());
                return;
            }
        }
    }
    if editor_proof.is_some_and(|proof| !proof.complete)
        || outline.is_some_and(|outline| !outline.ready_for_capture())
    {
        return;
    }
    if let Some((settled, bindings)) = fixture_witness {
        if let Some(bindings) = bindings {
            let (start_frame, start_count) = ready_schema_sample.expect("material fixture settled");
            let (texture_bytes, mesh_bytes) = material_witness.confirmed_resource_bytes();
            println!(
                "RECORDS_MATERIAL_RECEIPT {}",
                serde_json::json!({"space": pilot.space, "mesh_frame": frame, "bindings": bindings,
                    "settled_frames_observed": frame - start_frame,
                    "confirmed_scene_texture_bytes": texture_bytes, "confirmed_scene_mesh_bytes": mesh_bytes,
                    "generic_schema_lookups": mundus_records::schema_access_count() - start_count}),
            );
        }
        info!(
            mesh_frame = frame, settled_ms = settled.as_millis() as u64,
            exposure_ev100 = exposure.ev100, eye = ?eye,
            position = ?pose.translation(), rotation = ?pilot.pose.rotation,
            "spawn fixture capture"
        );
    }
    capture.progress = Progress::Capturing(frame);
    if let Some(scripted_water_seconds) = environment.scripted_seconds {
        info!(
            scripted_water_seconds,
            mesh_frame = frame,
            "spawn capture environment"
        );
    }
    info!("spawn capture request mesh_frame={frame}");
    if let Some(readback) = &capture.ambient_occlusion {
        if !readback.request(eye, frame) {
            error!("AO visibility capture was already requested");
            exit.write(AppExit::error());
        }
        return;
    }
    crate::main_view::screenshot(&mut commands).observe(
        move |mut screenshot: On<ScreenshotCaptured>,
              mut capture: ResMut<SpawnCapture>,
              graph: Option<ResMut<render_graph::Observation>>,
              mut exit: MessageWriter<AppExit>| {
            let image = std::mem::take(&mut screenshot.image);
            match capture.receive(image) {
                Ok(true) => {
                    info!("spawn capture receipt mesh_frame={frame}");
                    info!("spawn capture saved: {}", capture.path.display());
                    if let Some(mut graph) = graph {
                        graph.await_screenshot(frame);
                    } else {
                        exit.write(AppExit::Success);
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    error!(
                        "spawn capture failed for {}: {error}",
                        capture.path.display()
                    );
                    exit.write(AppExit::error());
                }
            }
        },
    );
}

impl SpawnCapture {
    fn ray_ready(&self, ray: Option<&crate::rtgi::Published>) -> bool {
        self.wait_for_ray.is_none_or(|wait| {
            ray.is_some_and(|r| {
                r.capture_ready() && (matches!(wait, RayWait::Result) || r.volume_ready())
            })
        })
    }
    pub(crate) fn requested_frame(&self) -> Option<u64> {
        match self.progress {
            Progress::Capturing(frame) => Some(frame),
            _ => None,
        }
    }

    fn receive(&mut self, image: Image) -> Result<bool, Box<dyn Error>> {
        if self.requested_frame().is_none() {
            return Ok(false);
        }
        self.progress = Progress::Finished;
        self.check_deadline()?;
        let rgb = image.try_into_dynamic()?.to_rgb8();
        if !contains_pixel_variation(rgb.as_raw()) {
            // Prepared pipelines can still yield a clear-only window image.
            self.progress = Progress::Settling(0);
            return Ok(false);
        }
        let mut png = Cursor::new(Vec::new());
        rgb.write_to(&mut png, image::ImageFormat::Png)?;
        self.check_deadline()?;
        File::create_new(&self.path)?.write_all(png.get_ref())?;
        self.complete.store(true, Ordering::Relaxed);
        Ok(true)
    }

    fn receive_ao(
        &mut self,
        image: ScreenSpaceAmbientOcclusionImage,
    ) -> Result<(), Box<dyn Error>> {
        self.check_deadline()?;
        if self.requested_frame() != Some(image.mesh_frame)
            || !matches!(image.bytes_per_texel, 2 | 4)
            || u64::from(image.width) * u64::from(image.height) * u64::from(image.bytes_per_texel)
                != image.bytes.len() as u64
        {
            return Err("invalid AO visibility capture".into());
        }
        let write_capture =
            |path: &std::path::Path, magic: &[u8; 8], data: &[u8]| -> std::io::Result<()> {
                let mut file = File::create_new(path)?;
                file.write_all(magic)?;
                for value in [
                    image.width,
                    image.height,
                    image.bytes_per_texel,
                    image.render_frame,
                ] {
                    file.write_all(&value.to_le_bytes())?;
                }
                file.write_all(&image.mesh_frame.to_le_bytes())?;
                file.write_all(data)
            };
        if let Some(guides) = &image.guides {
            let path = self.path.with_extension("aog");
            let guide_bytes = u64::from(image.width)
                * u64::from(image.height)
                * u64::from(image.bytes_per_texel + 4)
                + u64::from(image.width.div_ceil(2)) * u64::from(image.height.div_ceil(2)) * 8;
            if path == self.path || guides.len() as u64 != guide_bytes {
                return Err("invalid AO guide capture".into());
            }
            write_capture(&path, b"MUNDAOGD", guides)?;
            info!("spawn AO guides saved: {}", path.display());
        }
        write_capture(&self.path, b"MUNDUSAO", &image.bytes)?;
        self.progress = Progress::Finished;
        self.complete.store(true, Ordering::Relaxed);
        info!(
            "spawn AO visibility saved mesh_frame={} render_frame={} size={}x{} bytes_per_texel={} path={}",
            image.mesh_frame,
            image.render_frame,
            image.width,
            image.height,
            image.bytes_per_texel,
            self.path.display()
        );
        Ok(())
    }

    fn check_deadline(&self) -> Result<(), Box<dyn Error>> {
        if self.started.elapsed() >= TIMEOUT {
            return Err("timed out".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{
        asset::RenderAssetUsages,
        render::render_resource::{Extent3d, TextureDimension, TextureFormat},
    };

    fn captured(path: PathBuf) -> SpawnCapture {
        SpawnCapture {
            path,
            wait_for_terrain: false,
            wait_for_ray: None,
            wait_for_sun_fog: false,
            ambient_occlusion: None,
            started: Instant::now(),
            progress: Progress::Capturing(1),
            complete: Arc::new(AtomicBool::new(false)),
        }
    }

    fn visible(other: u8) -> Image {
        Image::new(
            Extent3d {
                width: 2,
                height: 1,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            vec![26, 41, 59, 255, 26, other, 59, 255],
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::default(),
        )
    }

    #[test]
    fn visual_capture_requires_four_consecutive_settled_updates() {
        let mut frames = 0;
        for ready in [true, true, true, false, true, true, true] {
            assert!(!settled_for_capture(&mut frames, ready));
        }
        assert!(settled_for_capture(&mut frames, true));
        assert!(settled_for_capture(&mut frames, true));
        assert!(!settled_for_capture(&mut frames, false));
    }

    #[test]
    fn ordinary_capture_accepts_fallback_and_explicit_ray_wait_requires_a_gpu_result() {
        let mut capture = captured("spawn.png".into());
        let pending = crate::rtgi::Published::default();
        assert!(capture.ray_ready(None));
        assert!(capture.ray_ready(Some(&pending)));
        capture.wait_for_ray = Some(RayWait::Result);
        assert!(!capture.ray_ready(None));
        assert!(!capture.ray_ready(Some(&pending)));
    }

    #[test]
    fn capture_retries_uniform_readback_and_ignores_a_late_frame() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("spawn.png");
        let mut capture = captured(path.clone());

        assert!(!capture.receive(visible(41)).unwrap());
        assert!(matches!(capture.progress, Progress::Settling(0)));
        assert!(!path.exists());
        assert!(!capture.complete.load(Ordering::Relaxed));
        assert!(!capture.receive(visible(42)).unwrap());
        assert!(!path.exists());

        capture.progress = Progress::Capturing(2);
        assert!(capture.receive(visible(42)).unwrap());
        let png = std::fs::read(&path).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(capture.complete.load(Ordering::Relaxed));
        assert!(!capture.receive(visible(43)).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), png);

        let mut another_capture = captured(path.clone());
        assert!(another_capture.receive(visible(44)).is_err());
        assert!(!another_capture.complete.load(Ordering::Relaxed));
        assert_eq!(std::fs::read(&path).unwrap(), png);
    }

    #[test]
    fn capture_rejects_a_readback_after_the_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("spawn.png");
        let mut capture = captured(path.clone());
        capture.started = Instant::now() - TIMEOUT;
        assert!(capture.receive(visible(42)).is_err());
        assert!(matches!(capture.progress, Progress::Finished));
        assert!(!capture.complete.load(Ordering::Relaxed));
        assert!(!path.exists());
    }

    #[test]
    fn ao_capture_writes_raw_visibility_and_generation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("spawn.ao");
        let mut capture = captured(path.clone());
        let pixels = vec![0, 56, 0, 60];
        capture
            .receive_ao(ScreenSpaceAmbientOcclusionImage {
                width: 2,
                height: 1,
                bytes_per_texel: 2,
                render_frame: 8,
                mesh_frame: 1,
                bytes: pixels.clone(),
                guides: Some(vec![9; 20]),
            })
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"MUNDUSAO");
        assert_eq!(&bytes[20..24], &8u32.to_le_bytes());
        assert_eq!(&bytes[24..32], &1u64.to_le_bytes());
        assert_eq!(&bytes[32..], pixels.as_slice());
        let guides = std::fs::read(path.with_extension("aog")).unwrap();
        assert_eq!(&guides[..8], b"MUNDAOGD");
        assert_eq!(&guides[8..32], &bytes[8..32]);
        assert_eq!(&guides[32..], &[9; 20]);
    }
}
