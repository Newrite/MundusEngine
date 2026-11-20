use std::{
    error::Error,
    fs::File,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bevy::{
    app::AppExit,
    prelude::*,
    render::view::screenshot::{Screenshot, ScreenshotCaptured},
};

use crate::{Pilot, geometry::MeshStream, stream::Stream, terrain, texture::TextureStream};

const SETTLED_FRAMES: u8 = 4;
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Resource)]
pub(crate) struct SpawnCapture {
    path: PathBuf,
    started: Instant,
    progress: Progress,
    complete: Arc<AtomicBool>,
}

enum Progress {
    Settling(u8),
    Capturing,
}

pub(crate) fn install(app: &mut App, path: PathBuf) -> Arc<AtomicBool> {
    let complete = Arc::new(AtomicBool::new(false));
    app.insert_resource(SpawnCapture {
        path,
        started: Instant::now(),
        progress: Progress::Settling(0),
        complete: complete.clone(),
    })
    .add_systems(Update, request_capture.after(terrain::update));
    complete
}

fn request_capture(
    mut commands: Commands,
    mut capture: ResMut<SpawnCapture>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    textures: Res<TextureStream>,
    meshes: Res<MeshStream>,
    mut exit: MessageWriter<AppExit>,
) {
    if capture.started.elapsed() >= TIMEOUT {
        error!("spawn capture timed out: {}", capture.path.display());
        exit.write(AppExit::error());
        return;
    }
    let Progress::Settling(frames) = &mut capture.progress else {
        return;
    };
    if !(stream.ready(&pilot.space) && textures.settled() && meshes.settled()) {
        *frames = 0;
        return;
    }
    *frames += 1;
    if *frames < SETTLED_FRAMES {
        return;
    }
    capture.progress = Progress::Capturing;
    commands.spawn(Screenshot::primary_window()).observe(
        |mut screenshot: On<ScreenshotCaptured>,
         capture: Res<SpawnCapture>,
         mut exit: MessageWriter<AppExit>| {
            let image = std::mem::take(&mut screenshot.image);
            match write_png(image, &capture.path) {
                Ok(()) => {
                    info!("spawn capture saved: {}", capture.path.display());
                    capture.complete.store(true, Ordering::Relaxed);
                    exit.write(AppExit::Success);
                }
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

fn write_png(image: Image, path: &Path) -> Result<(), Box<dyn Error>> {
    let mut png = Cursor::new(Vec::new());
    image
        .try_into_dynamic()?
        .to_rgb8()
        .write_to(&mut png, image::ImageFormat::Png)?;
    File::create_new(path)?.write_all(&png.into_inner())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_writes_a_png_without_replacing_an_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("spawn.png");
        write_png(Image::default(), &path).unwrap();
        let png = std::fs::read(&path).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(write_png(Image::default(), &path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), png);
    }
}
