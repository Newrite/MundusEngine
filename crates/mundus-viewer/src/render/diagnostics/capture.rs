use std::{fs, io, time::SystemTime};

use image::{Rgba, RgbaImage};

use super::*;

pub(super) fn write(
    job: &CaptureJob,
    frame: &Frame,
    stream: &Stream,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    fs::create_dir_all(&job.output)?;
    let staging = tempfile::Builder::new()
        .prefix("writing-")
        .tempdir_in(&job.output)?;
    let size = frame.size();
    let columns = if job.modes.len() > 1 { 2 } else { 1 };
    let rows = (job.modes.len() as u32).div_ceil(columns);
    let mut tiles = (job.modes.len() > 1).then(|| RgbaImage::new(size.x * columns, size.y * rows));
    let pixels = if job.pixels.is_empty() {
        vec![size / 2]
    } else {
        job.pixels.clone()
    };
    let mut modes = Vec::new();
    for (index, &mode) in job.modes.iter().enumerate() {
        let plane = frame
            .plane(mode)
            .ok_or_else(|| io::Error::other("diagnostic mode missing from frame"))?;
        let filename = format!("{}.png", mode.code());
        let image = visualize(frame, plane, job.depth_range);
        image.save(staging.path().join(&filename))?;
        let tile = UVec2::new(index as u32 % columns, index as u32 / columns) * size;
        if let Some(tiles) = &mut tiles {
            image::imageops::replace(tiles, &image, i64::from(tile.x), i64::from(tile.y));
        }
        let controls = pixels
            .iter()
            .map(|&pixel| {
                let sample = frame.sample(plane, pixel);
                let physical = checked_target_pixel(pixel, frame.camera.viewport_origin);
                serde_json::json!({
                    "viewport_pixel": pixel.to_array(),
                    "target_pixel": physical.map(|pixel| pixel.to_array()),
                    "sample": sample,
                    "placement_key": frame.placement_key(stream, pixel),
                })
            })
            .collect::<Vec<_>>();
        let range = match mode {
            Mode::Depth => Some([job.depth_range.near, job.depth_range.far]),
            Mode::Ao => Some([0., 1.]),
            _ => None,
        };
        modes.push(serde_json::json!({
            "mode": mode,
            "source": mode.source(),
            "units": mode.units(),
            "range": range,
            "image": filename,
            "source_render_frame": plane.source_frame,
            "availability": plane.availability,
            "tile_origin": tile.to_array(),
            "controls": controls,
        }));
    }
    let tiled_image = if let Some(tiles) = tiles {
        tiles.save(staging.path().join("tiles.png"))?;
        Some("tiles.png")
    } else {
        None
    };
    fs::write(
        staging.path().join("frame.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 1,
            "request": frame.request,
            "render_frame": frame.frame,
            "camera": frame.camera,
            "image_size": size.to_array(),
            "tile_image": tiled_image,
            "modes": modes,
        }))?,
    )?;
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos();
    let path = job
        .output
        .join(format!("frame-{timestamp}-{}", frame.frame));
    fs::rename(staging.path(), &path)?;
    Ok(path)
}

pub(super) fn visualize(frame: &Frame, plane: &Plane, depth_range: DepthRange) -> RgbaImage {
    let size = frame.size();
    if plane.availability.status != Status::Ready {
        return RgbaImage::from_fn(size.x, size.y, |x, y| {
            let stripe = (x.saturating_add(y) / 12).is_multiple_of(2);
            let rgb = match (plane.availability.status, stripe) {
                (Status::Disabled, false) => [42, 44, 49],
                (Status::Disabled, true) => [49, 51, 56],
                (Status::Pending, false) => [41, 54, 65],
                (Status::Pending, true) => [51, 65, 77],
                (_, false) => [61, 43, 52],
                (_, true) => [74, 51, 61],
            };
            Rgba([rgb[0], rgb[1], rgb[2], 255])
        });
    }
    let gray = |value: f32| {
        let value = (value.clamp(0., 1.) * 255.).round() as u8;
        Rgba([value, value, value, 255])
    };
    RgbaImage::from_fn(size.x, size.y, |x, y| {
        let index = y as usize * size.x as usize + x as usize;
        match plane.mode {
            Mode::Final => Rgba(plane.words[index].to_le_bytes()),
            Mode::Depth if plane.words[index] == 0 => uncovered(x, y),
            Mode::Depth => gray(1. - depth_range.unit(f32::from_bits(plane.words[index]))),
            Mode::Id if plane.words[2 * index + 1] == 0 => uncovered(x, y),
            Mode::Id => Rgba(id_color(plane.words[2 * index])),
            Mode::Ao => gray(f32::from_bits(plane.words[index])),
        }
    })
}

fn checked_target_pixel(pixel: UVec2, origin: [u32; 2]) -> Option<UVec2> {
    Some(UVec2::new(
        pixel.x.checked_add(origin[0])?,
        pixel.y.checked_add(origin[1])?,
    ))
}

fn uncovered(x: u32, y: u32) -> Rgba<u8> {
    if (x / 8 + y / 8).is_multiple_of(2) {
        Rgba([27, 38, 48, 255])
    } else {
        Rgba([34, 48, 59, 255])
    }
}

fn id_color(tag: u32) -> [u8; 4] {
    let mixed = tag.wrapping_mul(0x9e37_79b9);
    let value = mixed ^ mixed.rotate_right(17);
    let [r, g, b, _] = value.to_le_bytes();
    [r / 2 + 96, g / 2 + 96, b / 2 + 96, 255]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_valid_black_texel_and_unavailable_sources_remain_distinct() {
        let frame = Frame {
            request: 1,
            frame: 2,
            camera: CameraAtFrame {
                name: "MainEye",
                entity: 1,
                space: String::new(),
                world_from_view: Mat4::IDENTITY.to_cols_array_2d(),
                clip_from_view: Mat4::IDENTITY.to_cols_array_2d(),
                target_size: [20, 20],
                viewport_origin: [10, 10],
                viewport_size: [1, 1],
                main_pass_size: [1, 1],
            },
            placement: None,
            planes: Vec::new(),
        };
        let mut plane = Plane {
            mode: Mode::Ao,
            availability: Availability::READY,
            source_frame: Some(frame.frame),
            words: vec![0],
        };
        let sample = frame.sample(&plane, UVec2::ZERO);
        assert!(matches!(sample.value, Some(Value::Scalar(0.))));
        assert_eq!(sample.availability.status, Status::Ready);
        assert_eq!(
            *visualize(&frame, &plane, DepthRange::default()).get_pixel(0, 0),
            Rgba([0, 0, 0, 255])
        );
        for status in [Status::Disabled, Status::Pending, Status::Unsupported] {
            plane.availability = Availability::new(status, Some("source reason"));
            let sample = frame.sample(&plane, UVec2::ZERO);
            assert_eq!(sample.availability.status, status);
            assert!(sample.value.is_none());
            assert_ne!(
                *visualize(&frame, &plane, DepthRange::default()).get_pixel(0, 0),
                Rgba([0, 0, 0, 255])
            );
        }
    }
}
