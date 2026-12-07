use std::{
    fs,
    io::{self, BufWriter},
    path::Path,
    time::SystemTime,
};

use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};
use image::{Rgba, RgbaImage};

use super::*;

const CAPTION_HEIGHT: u32 = 24;
const METADATA_KEY: &str = "MundusFrame";

pub(super) fn write(
    job: &CaptureJob,
    frame: &Frame,
    stream: &Stream,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let (exact, probe) = match &job.controls {
        CaptureControls::Exact(pixels) => (pixels.as_slice(), None),
        CaptureControls::Editor(capture) => {
            capture.validate(frame).map_err(io::Error::other)?;
            (&[][..], capture.probe)
        }
    };
    fs::create_dir_all(&job.output)?;
    let staging = tempfile::Builder::new()
        .prefix("writing-")
        .tempdir_in(&job.output)?;
    let size = frame.size();
    let columns = if job.modes.len() > 1 { 2 } else { 1 };
    let rows = (job.modes.len() as u32).div_ceil(columns);
    let tile_size = UVec2::new(size.x, size.y + CAPTION_HEIGHT);
    let mut tiles = (job.modes.len() > 1).then(|| {
        RgbaImage::from_pixel(
            tile_size.x * columns,
            tile_size.y * rows,
            Rgba([23, 30, 37, 255]),
        )
    });
    let default = [probe.map_or(size / 2, |probe| probe.point.pixel)];
    let pixels = if exact.is_empty() { &default } else { exact };
    let mut modes = Vec::new();
    for (index, &mode) in job.modes.iter().enumerate() {
        let plane = frame
            .plane(mode)
            .ok_or_else(|| io::Error::other("diagnostic mode missing from frame"))?;
        let filename = format!("{}.png", mode.code());
        let origin = UVec2::new(index as u32 % columns, index as u32 / columns) * tile_size;
        let tile = if tiles.is_some() {
            origin + UVec2::new(0, CAPTION_HEIGHT)
        } else {
            UVec2::ZERO
        };
        let controls = pixels
            .iter()
            .filter(|_| !mode.world() || mode.producer_image()
                || (mode.spatial() && frame.plane(Mode::Id).is_some()))
            .map(|&pixel| {
                control_with_range(frame, plane, pixel, probe, job.ranges, |at| {
                    frame.placement_key(stream, at)
                })
            })
            .collect::<Vec<_>>();
        let range = job.ranges.endpoints(mode).or(match mode {
            Mode::Ao | Mode::Roughness | Mode::Metallic | Mode::GiCoverage | Mode::Shadow | Mode::ShadowLod => {
                Some([0., 1.])
            }
            Mode::GeometricNormal | Mode::ShadingNormal => Some([-1., 1.]),
            _ => None,
        });
        let map = frame.world.as_ref().and_then(|report| report.map(mode));
        let spatial_legend = (mode.spatial() || mode == Mode::ShadowLod).then(|| {
            let (title, entries) = spatial::legend(mode);
            serde_json::json!({
                "title": title,
                "entries": entries.iter().map(|class| serde_json::json!({"class": class, "style": class.style()})).collect::<Vec<_>>(),
            })
        });
        let receipt = serde_json::json!({
            "mode": mode,
            "source": mode.contract().source,
            "contract": mode.contract(),
            "units": mode.units(),
            "range": range,
            "display_encoding": mode.display_encoding(),
            "irradiance_volume": plane.gi,
            "terrain_source_availability": plane.terrain_source_availability,
            "geometry_replay": plane.geometry,
            "producer": plane.producer,
            "producer_legend": plane.producer.map(producers::Receipt::legend),
            "producer_labels": plane.producer.map(|receipt| receipt.title_lines(frame.frame)),
            "group_coverage": frame.world.as_ref().and_then(|report| report.group_coverage(mode)),
            "group_map_status": frame.world.as_ref().and_then(|report| report.group_coverage(mode)).map(world::GroupMapCoverage::status),
            "caster_witness_map": (mode == Mode::ShadowLod).then(|| frame.world.as_ref()?.shadow_witness_map()).flatten(),
            "caster_comparison": frame.world.as_ref().and_then(|report| report.shadow_witness(plane.producer?)),
            "main_caster_witness": (mode == Mode::MainLod).then(|| frame.world.as_ref()?.main_shadow_witness()).flatten(),
            "world_summary": frame.world.as_ref().filter(|_| mode.world()).map(|report| report.lines(mode)),
            "spatial_map": map,
            "spatial_legend": spatial_legend,
            "scene_source_render_frame": mode.spatial().then(|| frame.plane(Mode::Final)?.source_frame).flatten(),
            "image": filename,
            "source_render_frame": plane.source_frame,
            "availability": plane.availability,
            "tile_origin": tile.to_array(),
            "controls": controls,
        });
        let image = visualize(frame, plane, job.ranges);
        write_png(
            &staging.path().join(filename),
            &image,
            &metadata(job, frame, size, probe, std::slice::from_ref(&receipt)),
        )?;
        if let Some(tiles) = &mut tiles {
            image::imageops::replace(tiles, &image, i64::from(tile.x), i64::from(tile.y));
            let name = job.ranges.label(mode).map_or_else(
                || mode.label().to_owned(),
                |range| format!("{} · {range}", mode.label()),
            );
            let status = plane.availability.status.label();
            let caption = match plane.source_frame {
                Some(source) if frame.is_current_main_eye(plane) => {
                    format!("{name} · {status} · MainEye frame {source}")
                }
                Some(source) if source != frame.frame => {
                    format!("{name} · {status} · historical source frame {source}")
                }
                Some(source) => format!("{name} · {status} · source frame {source}"),
                None => format!("{name} · {status}"),
            };
            write_caption(tiles, origin, size.x, &caption);
        }
        modes.push(receipt);
    }
    let tiled_image = if let Some(tiles) = tiles {
        let size = UVec2::new(tiles.width(), tiles.height());
        write_png(
            &staging.path().join("tiles.png"),
            &tiles,
            &metadata(job, frame, size, probe, &modes),
        )?;
        Some("tiles.png")
    } else {
        None
    };
    let mut receipt = metadata(job, frame, size, probe, &modes);
    receipt["tile_image"] = serde_json::json!(tiled_image);
    if let Some(world) = &frame.world {
        receipt["open_world"] = serde_json::to_value(world)?;
    }
    fs::write(
        staging.path().join("frame.json"),
        serde_json::to_vec_pretty(&receipt)?,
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

#[cfg(test)]
fn control(
    frame: &Frame,
    plane: &Plane,
    pixel: UVec2,
    probe: Option<EditorProbe>,
    placement_at: impl FnOnce(UVec2) -> Option<String>,
) -> serde_json::Value {
    control_with_range(frame, plane, pixel, probe, DisplayRanges::default(), placement_at)
}

fn control_with_range(
    frame: &Frame,
    plane: &Plane,
    pixel: UVec2,
    probe: Option<EditorProbe>,
    ranges: DisplayRanges,
    placement_at: impl FnOnce(UVec2) -> Option<String>,
) -> serde_json::Value {
    let probe = probe.filter(|probe| probe.point.mode == plane.mode);
    let sample_pixel = if probe.is_some()
        && pixel.cmplt(frame.size()).all()
        && plane.availability.status == Status::Ready
    {
        geometry::marker_source(frame, plane, pixel)
    } else {
        pixel
    };
    let is_producer = plane.mode.producer_image();
    let source = ProducerProbe::at(frame, plane, sample_pixel);
    let source_changed = plane.availability.status == Status::Ready
        && probe
            .and_then(|probe| probe.producer)
            .is_some_and(|anchor| !source.is_some_and(|actual| anchor.matches(actual)));
    let sample = if plane.mode.spatial() {
        Sample::empty(Availability::unsupported("group map has no per-pixel value"))
    } else if source_changed {
        Sample::empty(Availability::new(
            Status::Uncovered,
            Some("probe producer plane changed before capture"),
        ))
    } else {
        frame.sample(plane, sample_pixel)
    };
    let viewport_sample = (plane.availability.status == Status::Ready
        && !source_changed
        && sample_pixel.cmplt(frame.size()).all()
        && !plane.mode.spatial()
        && (!is_producer || source.is_some()))
    .then_some(sample_pixel.to_array());
    let target_pixel =
        |pixel| checked_target_pixel(pixel, frame.camera.viewport_origin).map(|p| p.to_array());
    let raster_pixel = (preview::selected_points(plane.mode) && viewport_sample.is_some())
        .then(|| geometry::raster_pixel(frame, sample_pixel).map(|p| p.to_array()))
        .flatten();
    let main_pass_pixel = (viewport_sample.is_some() && plane.mode.has_main_pass_sample())
        .then(|| geometry::raster_pixel(frame, sample_pixel))
        .flatten();
    let main_surface_key = (!is_producer && !preview::selected_points(plane.mode))
        .then(|| placement_at(sample_pixel))
        .flatten();
    let placement = if preview::selected_points(plane.mode) {
        (sample.availability.status == Status::Ready)
            .then(|| plane.geometry.as_ref()?.placement_key().map(str::to_owned))
            .flatten()
    } else if plane.mode.spatial() || matches!(plane.mode, Mode::VertexColor | Mode::Overdraw) {
        None
    } else {
        main_surface_key.clone()
    };
    serde_json::json!({
        "viewport_pixel": pixel.to_array(),
        "target_pixel": (!is_producer).then(|| target_pixel(pixel)).flatten(),
        "sample_viewport_pixel": viewport_sample,
        "sample_target_pixel": (!is_producer && viewport_sample.is_some()).then(|| target_pixel(sample_pixel)).flatten(),
        "raster_pixel": raster_pixel,
        "main_pass_pixel": main_pass_pixel.map(|p| p.to_array()),
        "attachment_pixel": main_pass_pixel.map(|p| {
            if plane.mode == Mode::Ao { p - UVec2::from_array(frame.camera.viewport_origin) } else { p }
        }).map(|p| p.to_array()),
        "producer_pixel": source.filter(|_| !source_changed).map(|source| source.texel),
        "sample": sample,
        "visible_geometry_source": viewport_sample.and_then(|_| geometry::visible_source_at(frame, plane, sample_pixel)),
        "placement_key": placement,
        "main_surface_placement_key": main_surface_key,
        "display_clamped": (sample.availability.status == Status::Ready && ranges.endpoints(plane.mode).is_some())
            .then(|| sample.value.is_some_and(|value| ranges.clamps(plane.mode, value))),
    })
}

fn metadata(
    job: &CaptureJob,
    frame: &Frame,
    size: UVec2,
    probe: Option<EditorProbe>,
    modes: &[serde_json::Value],
) -> serde_json::Value {
    let shared = job.modes.len() > 1
        && job.modes.iter().all(|&mode| {
            frame
                .plane(mode)
                .is_some_and(|plane| frame.is_current_main_eye(plane))
        });
    let editor_probe = probe.map(|probe| serde_json::json!({
        "mode": probe.point.mode,
        "pinned": probe.pinned,
        "displayed_render_frame": probe.displayed_frame,
        "viewport_pixel": probe.point.pixel.to_array(),
        "target_pixel": (!probe.point.mode.producer_image()).then(|| {
            checked_target_pixel(probe.point.pixel, frame.camera.viewport_origin).map(|pixel| pixel.to_array())
        }).flatten(),
        "producer": probe.producer,
    }));
    serde_json::json!({
        "schema_version": 1,
        "request": frame.request,
        "render_frame": frame.frame,
        "camera": frame.camera,
        "image_size": size.to_array(),
        "shared_main_eye_render_frame": shared.then_some(frame.frame),
        "editor_probe": editor_probe,
        "modes": modes,
        "timing": frame.timing,
    })
}

fn write_png(
    path: &Path,
    image: &RgbaImage,
    receipt: &serde_json::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let output = BufWriter::new(fs::File::create(path)?);
    let mut encoder = png::Encoder::new(output, image.width(), image.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_srgb(png::SrgbRenderingIntent::RelativeColorimetric);
    encoder.add_itxt_chunk(METADATA_KEY.to_owned(), serde_json::to_string(receipt)?)?;
    let mut writer = encoder.write_header()?;
    writer.write_image_data(image.as_raw())?;
    writer.finish()?;
    Ok(())
}

fn visualize_spatial(frame: &Frame, plane: &Plane) -> RgbaImage {
    let size = frame.size();
    let scene = frame.plane(Mode::Final).filter(|scene| {
        scene.availability.status == Status::Ready && scene.source_frame == Some(frame.frame)
    });
    let mut image = RgbaImage::from_fn(size.x, size.y, |x, y| {
        let gray = scene.map_or(34, |scene| {
            let [r, g, b, _] = scene.words[(y * size.x + x) as usize].to_le_bytes();
            ((f32::from(r) * 0.2126 + f32::from(g) * 0.7152 + f32::from(b) * 0.0722) * 0.68
                + 255. * 0.06)
                .round() as u8
        });
        Rgba([gray, gray, gray, 255])
    });
    if let Some(map) = frame
        .world
        .as_ref()
        .and_then(|report| report.map(plane.mode))
    {
        for &mark in &map.marks {
            for edge in map.edges(mark) {
                raster_stroke(
                    &mut image,
                    edge.map(|point| point * size.as_vec2()),
                    mark.class.style(),
                );
            }
        }
    }

    if plane.mode == Mode::MainLod
        && plane.availability.status == Status::Ready
        && let Some(map) = frame.world.as_ref().and_then(world::Report::main_shadow_witness)
    {
        draw_comparison(&mut image, map, [Vec2::ZERO, size.as_vec2()], "Main source bounds");
    }

    let state = plane
        .availability
        .reason
        .unwrap_or(plane.availability.status.label());
    caption_box(
        &mut image,
        UVec2::ZERO,
        size.x.min(620),
        &format!(
            "{} · {} frame {} · {state}",
            plane.mode.label(),
            frame.camera.name,
            frame.frame
        ),
    );
    if let Some(coverage) = frame.world.as_ref().and_then(|report| report.group_coverage(plane.mode)) {
        for (row, line) in coverage.lines().iter().enumerate() {
            let y = (row as u32 + 1) * CAPTION_HEIGHT;
            if y + CAPTION_HEIGHT > size.y {
                break;
            }
            caption_box(&mut image, UVec2::new(0, y), size.x.min(text_width(line) + 16), line);
        }
    }
    let (title, entries) = spatial::legend(plane.mode);
    // Keep the entire legend visible in a narrow viewport by wrapping palette
    // entries before composing the footer onto the scene.
    let mut x = 0;
    let mut y = CAPTION_HEIGHT;
    let mut labels = Vec::new();
    for entry in entries {
        let style = entry.style();
        let width = text_width(style.label).saturating_add(38).min(size.x);
        if x != 0 && x + width > size.x {
            x = 0;
            y += CAPTION_HEIGHT;
        }
        labels.push((UVec2::new(x, y), width, style));
        x += width;
    }
    let footer = size.y.saturating_sub(y + CAPTION_HEIGHT);
    caption_box(&mut image, UVec2::new(0, footer), size.x, title);
    for (offset, width, style) in labels {
        let origin = offset + UVec2::new(0, footer);
        if origin.y + CAPTION_HEIGHT > size.y || width <= 30 {
            continue;
        }
        caption_box(&mut image, origin, width, "");
        let swatch = origin.as_vec2() + Vec2::new(8., 12.);
        raster_stroke(&mut image, [swatch, swatch + Vec2::new(17., 0.)], style);
        write_caption(
            &mut image,
            origin + UVec2::new(22, 0),
            width - 22,
            style.label,
        );
    }
    image
}

fn text_width(text: &str) -> u32 {
    let Ok(font) = FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT) else {
        return 0;
    };
    let scaled = font.as_scaled(PxScale::from(14.));
    text.chars()
        .map(|letter| scaled.h_advance(scaled.glyph_id(letter)))
        .sum::<f32>()
        .ceil() as u32
}

fn caption_box(image: &mut RgbaImage, origin: UVec2, width: u32, text: &str) {
    if width == 0 || origin.y + CAPTION_HEIGHT > image.height() {
        return;
    }
    for y in origin.y..origin.y + CAPTION_HEIGHT {
        for x in origin.x..(origin.x + width).min(image.width()) {
            image.put_pixel(x, y, Rgba([24, 28, 33, 255]));
        }
    }
    write_caption(image, origin, width, text);
}

fn raster_stroke(image: &mut RgbaImage, edge: [Vec2; 2], style: spatial::Style) {
    let [r, g, b] = style.rgb;
    let color = Rgba([r, g, b, 255]);
    for [from, to] in spatial::strokes(edge, style.dashed) {
        let steps = (to - from).abs().max_element().ceil() as u32;
        let radius = (style.width * 0.5).floor() as i32;
        for i in 0..=steps {
            let point = from
                .lerp(to, i as f32 / steps.max(1) as f32)
                .round()
                .as_ivec2();
            for y in point.y - radius..=point.y + radius {
                for x in point.x - radius..=point.x + radius {
                    if x >= 0 && y >= 0 && (x as u32) < image.width() && (y as u32) < image.height()
                    {
                        image.put_pixel(x as u32, y as u32, color);
                    }
                }
            }
        }
    }
}

fn write_caption(image: &mut RgbaImage, origin: UVec2, width: u32, text: &str) {
    let Ok(font) = FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT) else {
        return;
    };
    let scale = PxScale::from(14.);
    let scaled = font.as_scaled(scale);
    let mut position = point(origin.x as f32 + 8., origin.y as f32 + 4. + scaled.ascent());
    let mut previous = None;
    for character in text.chars() {
        let glyph = scaled.glyph_id(character);
        if let Some(previous) = previous {
            position.x += scaled.kern(previous, glyph);
        }
        let advance = scaled.h_advance(glyph);
        if position.x + advance >= (origin.x + width).saturating_sub(6) as f32 {
            break;
        }
        if let Some(outline) = font.outline_glyph(glyph.with_scale_and_position(scale, position)) {
            let bounds = outline.px_bounds();
            outline.draw(|x, y, coverage| {
                let x = bounds.min.x as i64 + i64::from(x);
                let y = bounds.min.y as i64 + i64::from(y);
                if x < i64::from(origin.x)
                    || x >= i64::from(origin.x + width)
                    || y < i64::from(origin.y)
                    || y >= i64::from(origin.y + CAPTION_HEIGHT)
                {
                    return;
                }
                let pixel = image.get_pixel_mut(x as u32, y as u32);
                for channel in &mut pixel.0[..3] {
                    *channel =
                        (f32::from(*channel) + (240. - f32::from(*channel)) * coverage) as u8;
                }
            });
        }
        position.x += advance;
        previous = Some(glyph);
    }
}

pub(super) fn visualize(frame: &Frame, plane: &Plane, ranges: DisplayRanges) -> RgbaImage {
    let size = frame.size();
    if plane.mode.spatial() {
        return visualize_spatial(frame, plane);
    }
    if plane.mode.producer_image()
        && plane.availability.status == Status::Ready
        && let Some(receipt) = plane.producer
    {
        return visualize_producer(frame, plane, receipt);
    }
    if plane.mode.world() {
        let mut image = RgbaImage::from_pixel(size.x, size.y, Rgba([25, 34, 42, 255]));
        if size.y >= CAPTION_HEIGHT {
            write_caption(&mut image, UVec2::ZERO, size.x, plane.mode.label());
        }
        if size.y >= 2 * CAPTION_HEIGHT {
            let state = plane.availability.reason.unwrap_or(plane.availability.status.label());
            write_caption(&mut image, UVec2::new(0, CAPTION_HEIGHT), size.x,
                &format!("{} · frame {} · {state}", frame.camera.name, frame.frame));
        }
        if let Some(report) = &frame.world {
            for (row, line) in report.lines(plane.mode).into_iter().enumerate() {
                let y = 52 + row as u32 * CAPTION_HEIGHT;
                if y + CAPTION_HEIGHT > size.y {
                    break;
                }
                write_caption(&mut image, UVec2::new(0, y), size.x, &line);
            }
        }
        return image;
    }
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
    if plane.mode.geometry().is_some_and(|mode| mode.selected()) {
        return selected_points(frame, plane);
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
            Mode::Depth => gray(1. - ranges.depth.unit(f32::from_bits(plane.words[index]))),
            Mode::Id => match plane.words[2 * index + 1] {
                1 => Rgba(id_color(plane.words[2 * index])),
                2 => Rgba([128, 94, 43, 255]),
                3 | 4 => Rgba([89, 94, 102, 255]),
                _ => uncovered(x, y),
            },
            Mode::Ao if plane.words[2 * index + 1] != 0 => uncovered(x, y),
            Mode::Ao => gray(f32::from_bits(plane.words[2 * index])),
            mode if mode.geometry().is_some() => {
                let start = index * mode.words() as usize;
                match geometry::sample(plane, start).value {
                    Some(Value::Scalar(value)) if mode == Mode::TriangleDensity => {
                        gray(log_display(value, ranges.density_max, 65536.))
                    }
                    Some(Value::Scalar(value)) => gray(value),
                    Some(Value::Count(value)) => gray(log_display(value as f32, ranges.overdraw_max as f32, 1.)),
                    Some(Value::Vector(value)) => vector_color(mode, value, frame.camera.exposure),
                    Some(Value::VertexColor([r, g, b, _])) => {
                        vector_color(mode, [r, g, b], frame.camera.exposure)
                    }
                    _ if mode == Mode::VertexColor && f32::from_bits(plane.words[start + 4]) == -1. => {
                        Rgba([69, 46, 63, 255])
                    }
                    _ => uncovered(x, y),
                }
            }
            mode => {
                let start = index * mode.words() as usize;
                match deferred::sample(mode, &plane.words[start..][..mode.words() as usize]).value {
                    Some(Value::Scalar(value)) => gray(value),
                    Some(Value::Shadow(value)) => gray(value.visibility),
                    Some(Value::Vector(value)) => vector_color(mode, value, frame.camera.exposure),
                    _ => uncovered(x, y),
                }
            }
        }
    })
}

fn log_display(value: f32, max: f32, scale: f32) -> f32 {
    (1. + scale * value).log2() / (1. + scale * max).log2()
}

fn visualize_producer(frame: &Frame, plane: &Plane, receipt: producers::Receipt) -> RgbaImage {
    let size = frame.size();
    let mut image = RgbaImage::from_fn(size.x, size.y, |x, y| {
        let index = (y as usize * size.x as usize + x as usize) * plane.mode.words() as usize;
        match producers::sample(plane, index).value {
            Some(Value::Scalar(depth)) => {
                let gray = ((0.16 + 0.84 * depth) * 255.).round() as u8;
                Rgba([gray, gray, gray, 255])
            }
            Some(Value::Reflection(sample)) => vector_color(plane.mode, sample.rgb, 1.),
            _ => uncovered(x, y),
        }
    });
    let mut lines = vec![plane.mode.label().to_owned()];
    lines.extend(receipt.title_lines(frame.frame));
    if let Some(report) = &frame.world {
        if let Some(witness) = report.shadow_witness(receipt) {
            lines.extend(witness.lines());
        }
        if plane.mode == Mode::ShadowLod {
            let [min, max] = producers::fit(size.as_vec2(), receipt.size());
            if let Some(coverage) = report.group_coverage(plane.mode) {
                lines.extend(coverage.lines());
            }
            if let Some(map) = report.map(plane.mode) {
                for (class, edge) in map.paint_edges() {
                    raster_stroke(&mut image, edge.map(|point| min + point * (max - min)), class.style());
                }
            }
            if let Some(map) = report.shadow_witness_map() {
                draw_comparison(&mut image, map, [min, max], "Caster source bounds");
            }
        }
    }
    for (row, line) in lines.iter().enumerate() {
        let y = row as u32 * CAPTION_HEIGHT;
        if y + CAPTION_HEIGHT > size.y {
            break;
        }
        caption_box(&mut image, UVec2::new(0, y), text_width(line).saturating_add(16).min(size.x), line);
    }
    caption_box(&mut image, UVec2::new(0, size.y.saturating_sub(CAPTION_HEIGHT)), size.x, receipt.legend());
    image
}

fn draw_comparison(
    image: &mut RgbaImage,
    map: &spatial::Map,
    [min, max]: [Vec2; 2],
    label: &str,
) {
    let Some(&mark) = map.marks.first() else { return };
    let style = mark.class.style();
    let project = |point: Vec2| min + point * (max - min);
    for edge in map.edges(mark) {
        raster_stroke(image, edge.map(project), style);
    }
    let [lo, hi] = mark.screen_bounds.map(|p| project(Vec2::from_array(p)));
    let width = text_width(label).saturating_add(16).min(image.width());
    let right = hi.x + width as f32 + 22. <= image.width() as f32;
    let anchor = Vec2::new(if right { hi.x } else { lo.x }, lo.y);
    let pos = Vec2::new(if right { anchor.x + 20. } else { anchor.x - 20. - width as f32 },
        anchor.y - CAPTION_HEIGHT as f32 - 12.)
        .max(Vec2::ZERO)
        .min(Vec2::new(image.width().saturating_sub(width) as f32,
            image.height().saturating_sub(CAPTION_HEIGHT) as f32));
    let leader = [
        anchor,
        Vec2::new(if right { pos.x } else { pos.x + width as f32 }, pos.y + CAPTION_HEIGHT as f32 * 0.5),
    ];
    raster_stroke(image, leader, spatial::Style { rgb: [13, 14, 17], width: 4., ..style });
    raster_stroke(image, leader, style);
    caption_box(image, pos.as_uvec2(), width, label);
}

fn selected_points(frame: &Frame, plane: &Plane) -> RgbaImage {
    let size = frame.size();
    let mut image = RgbaImage::from_fn(size.x, size.y, uncovered);
    let radius = geometry::marker_radius(frame, plane);
    let mut nearest = (radius > 0).then(|| vec![u8::MAX; plane.words.len() / 4]);
    for (index, words) in plane.words.chunks_exact(4).enumerate() {
        if f32::from_bits(words[3]) != 1. {
            continue;
        }
        let pixel = UVec2::new(index as u32 % size.x, index as u32 / size.x);
        let Some(Value::Vector(value)) = geometry::sample(plane, index * 4).value else {
            continue;
        };
        let color = if plane.mode == Mode::Vertices {
            Rgba([255, 197, 89, 255])
        } else {
            vector_color(plane.mode, value, frame.camera.exposure)
        };
        let Some(nearest) = nearest.as_mut() else {
            image.put_pixel(pixel.x, pixel.y, color);
            continue;
        };
        for (offset, distance_squared) in geometry::marker_offsets(radius) {
            let at = (pixel.as_ivec2() + offset).as_uvec2();
            if !at.cmplt(size).all() {
                continue;
            }
            let prior = &mut nearest[(at.y as usize * size.x as usize) + at.x as usize];
            // The first point in row-major order wins an equal-distance tie.
            if distance_squared < *prior {
                *prior = distance_squared;
                image.put_pixel(at.x, at.y, color);
            }
        }
    }
    image
}

fn vector_color(mode: Mode, vector: [f32; 3], exposure: f32) -> Rgba<u8> {
    let light = matches!(mode, Mode::Direct | Mode::Indirect | Mode::ReflectionLod | Mode::ScreenReflectionSource);
    let normal = matches!(
        mode,
        Mode::ShadingNormal | Mode::GeometricNormal | Mode::VertexNormals
    );
    let rgb = vector.map(|component| {
        let v = component.max(0.);
        let intensity = if normal {
            component.mul_add(0.5, 0.5)
        } else {
            let linear = if light {
                let exposed = v * exposure;
                exposed / (1. + exposed)
            } else {
                v.min(1.)
            };
            if linear <= 0.003_130_8 {
                12.92 * linear
            } else {
                1.055 * linear.powf(1. / 2.4) - 0.055
            }
        };
        (intensity.clamp(0., 1.) * 255.).round() as u8
    });
    Rgba([rgb[0], rgb[1], rgb[2], 255])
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

    const CAPTION_HEIGHT: u32 = 24;
    const METADATA_KEY: &str = "MundusFrame";

    fn test_frame(size: UVec2) -> Frame {
        Frame {
            request: 1,
            frame: 2,
            camera: CameraAtFrame {
                name: "MainEye",
                entity: 1,
                space: String::new(),
                world_from_view: Mat4::IDENTITY.to_cols_array_2d(),
                clip_from_view: Mat4::IDENTITY.to_cols_array_2d(),
                target_size: (size + UVec2::splat(20)).to_array(),
                viewport_origin: [10, 10],
                viewport_size: size.to_array(),
                main_pass_size: size.to_array(),
                exposure: 1.,
            },
            placement: None,
            selected_placement: None,
            planes: Vec::new(),
            timing: None,
            world: None,
            preview: None,
        }
    }

    #[test]
    fn numeric_ranges_only_change_the_image_and_saturation_flag() {
        let frame = test_frame(UVec2::new(1, 1));
        for (mode, words) in [
            (Mode::Depth, vec![1400_f32.to_bits()]),
            (Mode::TriangleDensity, vec![0.05_f32.to_bits(), 2_f32.to_bits()]),
            (Mode::Overdraw, vec![32_f32.to_bits()]),
        ] {
            let plane = Plane {
                mode, words, availability: Availability::READY, source_frame: Some(frame.frame),
                gi: None, terrain_source_availability: None, geometry: None, producer: None,
            };
            let narrow = DisplayRanges { depth: DepthRange::new(0., 1000.).unwrap(), density_max: 0.02, overdraw_max: 31 };
            let wide = DisplayRanges { depth: DepthRange::new(0., 2500.).unwrap(), density_max: 2., overdraw_max: 128 };
            let first = control_with_range(&frame, &plane, UVec2::ZERO, None, narrow, |_| Some("base:0x1".into()));
            let second = control_with_range(&frame, &plane, UVec2::ZERO, None, wide, |_| Some("base:0x1".into()));
            assert_eq!(first["sample"], second["sample"]);
            assert_eq!(first["display_clamped"], true);
            assert_eq!(second["display_clamped"], false);
            assert_ne!(visualize(&frame, &plane, narrow), visualize(&frame, &plane, wide));
            if mode == Mode::Overdraw {
                assert!(first["placement_key"].is_null());
                assert_eq!(first["main_surface_placement_key"], "base:0x1");
            }
        }
    }

    #[test]
    fn vertex_color_does_not_assign_the_main_surface_key_to_the_replay() {
        let frame = test_frame(UVec2::ONE);
        let plane = Plane {
            mode: Mode::VertexColor, words: [0_f32, 0., 0., 0., 1.].map(f32::to_bits).to_vec(),
            availability: Availability::READY, source_frame: Some(frame.frame),
            gi: None, terrain_source_availability: None, geometry: None, producer: None,
        };
        let report = control(&frame, &plane, UVec2::ZERO, None, |_| Some("base:0x1".into()));
        assert!(report["placement_key"].is_null());
        assert_eq!(report["main_surface_placement_key"], "base:0x1");
        assert_eq!(report["sample"]["status"], "ready");
    }

    #[test]
    fn probes_distinguish_id_background_untagged_and_portal_with_same_raw_tag() {
        let frame = test_frame(UVec2::new(4, 1));
        let plane = Plane {
            mode: Mode::Id, words: vec![0, 0, 0, 3, 5, 2, u32::MAX - 1, 1],
            availability: Availability::READY, source_frame: Some(frame.frame),
            gi: None, terrain_source_availability: None, geometry: None, producer: None,
        };
        let image = visualize(&frame, &plane, DisplayRanges::default());
        let classes = ["clear_depth", "untagged_surface", "ambiguous_portal", "terrain"];
        for (x, class) in classes.into_iter().enumerate() {
            assert_eq!(frame.sample(&plane, UVec2::new(x as u32, 0)).source, Some(class));
        }
        assert_ne!(image.get_pixel(0, 0), image.get_pixel(1, 0));
        assert_eq!(image.get_pixel(3, 0).0, [131, 150, 203, 255]);
    }

    #[test]
    fn ao_keeps_neutral_resolve_and_maps_the_actual_local_attachment_texel() {
        let mut frame = test_frame(UVec2::new(4, 2));
        frame.camera.main_pass_size = [2, 1];
        let mut plane = Plane {
            mode: Mode::Ao, words: [1_f32.to_bits(), 1].repeat(8),
            availability: Availability::READY, source_frame: Some(frame.frame),
            gi: None, terrain_source_availability: None, geometry: None, producer: None,
        };
        let pixel = UVec2::new(3, 1);
        let clear = control(&frame, &plane, pixel, None, |_| None);
        assert_eq!(clear["sample"]["source"], "clear_depth_resolve");
        assert_eq!(clear["sample"]["status"], "uncovered");
        assert_eq!(clear["sample"]["value"], 1.0);
        assert_eq!(clear["attachment_pixel"], serde_json::json!([1, 0]));
        assert_eq!(clear["main_pass_pixel"], serde_json::json!([11, 10]));
        plane.words[15] = 0;
        assert_eq!(frame.sample(&plane, pixel).availability.status, Status::Ready);
    }

    #[test]
    fn selected_markers_use_the_same_nearest_point_as_hover() {
        let size = UVec2::new(24, 8);
        let mut frame = test_frame(size);
        frame.camera.main_pass_size = [12, 4];
        let first = UVec2::new(10, 3);
        let second = UVec2::new(13, 3);
        let tie_lower = UVec2::new(10, 4);
        let tie_upper = UVec2::new(12, 2);
        let middle = UVec2::new(11, 3);
        let normals = [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
        for (points, expected) in [
            ([first, second], first),
            ([tie_lower, tie_upper], tie_upper),
        ] {
            let mut plane = Plane {
                mode: Mode::VertexNormals,
                availability: Availability::READY,
                source_frame: Some(frame.frame),
                gi: None,
                terrain_source_availability: None,
                geometry: None,
                producer: None,
                words: [0.0_f32, 0.0, 0.0, -2.0]
                    .map(f32::to_bits)
                    .repeat((size.x * size.y) as usize),
            };
            for (pixel, [x, y, z]) in points.into_iter().zip(normals) {
                let index = ((pixel.y * size.x + pixel.x) * 4) as usize;
                plane.words[index..index + 4].copy_from_slice(&[x, y, z, 1.0].map(f32::to_bits));
            }
            let image = visualize(&frame, &plane, DisplayRanges::default());
            assert_eq!(geometry::marker_source(&frame, &plane, middle), expected);
            assert_eq!(
                image.get_pixel(middle.x, middle.y),
                image.get_pixel(expected.x, expected.y),
            );
            assert_eq!(
                frame.sample(&plane, middle).availability.status,
                Status::Uncovered
            );
            let probe = EditorProbe {
                point: Probe {
                    mode: plane.mode,
                    pixel: middle,
                },
                pinned: true,
                displayed_frame: Some(frame.frame - 1),
                producer: None,
            };
            let saved = control(&frame, &plane, middle, Some(probe), |_| None);
            assert_eq!(saved["viewport_pixel"], serde_json::json!([11, 3]));
            assert_eq!(saved["target_pixel"], serde_json::json!([21, 13]));
            assert_eq!(
                saved["sample_viewport_pixel"],
                serde_json::json!(expected.to_array())
            );
            assert_eq!(
                saved["sample_target_pixel"],
                serde_json::json!((expected + UVec2::splat(10)).to_array())
            );
            assert_eq!(
                saved["raster_pixel"],
                serde_json::json!([10 + expected.x / 2, 10 + expected.y / 2])
            );
            assert_eq!(saved["sample"]["status"], "ready");
            let exact = control(&frame, &plane, middle, None, |_| None);
            assert_eq!(exact["sample_viewport_pixel"], serde_json::json!([11, 3]));
            assert_eq!(exact["sample"]["status"], "uncovered");
            for (pixel, normal) in points.into_iter().zip(normals) {
                assert_eq!(geometry::marker_source(&frame, &plane, pixel), pixel);
                assert_eq!(
                    *image.get_pixel(pixel.x, pixel.y),
                    vector_color(plane.mode, normal, frame.camera.exposure),
                );
                assert!(
                    matches!(frame.sample(&plane, pixel).value, Some(Value::Vector(v)) if v == normal)
                );
            }
        }
    }

    #[test]
    fn editor_capture_rejects_reinterpreting_the_anchor_after_a_space_or_viewport_change() {
        let size = UVec2::new(24, 8);
        let mut frame = test_frame(size);
        let eye = Entity::from_raw_u32(1).unwrap();
        frame.camera.entity = eye.to_bits();
        frame.camera.space = "courtyard".to_owned();
        let viewport = preview::Viewport {
            eye,
            target: frame.camera.target_size.into(),
            rect: URect::from_corners(UVec2::splat(10), UVec2::splat(10) + size),
            scale: 1.0_f32.to_bits(),
        };
        let capture = EditorCapture {
            viewport,
            space: "courtyard".to_owned(),
            selected_placement: None,
            probe: None,
        };
        assert!(capture.validate(&frame).is_ok());
        frame.camera.viewport_origin[0] += 1;
        assert!(capture.validate(&frame).is_err());
        frame.camera.viewport_origin[0] -= 1;
        frame.camera.space = "observatory".to_owned();
        assert!(capture.validate(&frame).is_err());
        frame.camera.space = "courtyard".to_owned();
        let keyed = |key: &str| GeometryPlacement::Keyed {
            key: std::borrow::Cow::Owned(key.parse().unwrap()),
        };
        let placement_a = keyed("mundus.base:0x4");
        let placement_b = keyed("mundus.base:0x5");
        let capture = EditorCapture {
            selected_placement: Some(placement_a),
            ..capture
        };
        frame.selected_placement = Some(placement_b);
        assert!(capture.validate(&frame).unwrap_err().contains("selected placement"));
        frame.selected_placement = None;
        assert!(capture.validate(&frame).unwrap_err().contains("selected placement"));
        frame.selected_placement = capture.selected_placement.clone();
        assert!(capture.validate(&frame).is_ok());
    }

    #[test]
    fn anonymous_placement_capture_rejects_another_tree_or_a_cleared_selection() {
        let size = UVec2::new(24, 8);
        let mut frame = test_frame(size);
        let eye = Entity::from_raw_u32(1).unwrap();
        frame.camera.entity = eye.to_bits();
        frame.camera.space = "coastal-highlands".to_owned();
        let tree = |id: &'static str| GeometryPlacement::Published {
            id: id.into(),
            page: None,
        };
        let capture = EditorCapture {
            viewport: preview::Viewport {
                eye,
                target: frame.camera.target_size.into(),
                rect: URect::from_corners(UVec2::splat(10), UVec2::splat(10) + size),
                scale: 1.0_f32.to_bits(),
            },
            space: frame.camera.space.clone(),
            selected_placement: Some(tree("tree-a")),
            probe: None,
        };
        frame.selected_placement = Some(tree("tree-a"));
        assert!(capture.validate(&frame).is_ok());
        frame.selected_placement = Some(tree("tree-b"));
        assert!(capture.validate(&frame).is_err());
        frame.selected_placement = None;
        assert!(capture.validate(&frame).is_err());
    }

    #[test]
    fn a_producer_pin_keeps_the_texel_across_frames_and_rejects_another_layer() {
        use producers::{Receipt, ShadowKey, ShadowState};
        let size = UVec2::new(8, 4);
        let frame = test_frame(size);
        let mut plane = Plane {
            mode: Mode::ShadowLod,
            availability: Availability::READY,
            source_frame: Some(10),
            gi: None,
            terrain_source_availability: None,
            geometry: None,
            producer: None,
            words: vec![0.7_f32.to_bits(); (size.x * size.y) as usize],
        };
        let producer = |layer, source_render_frame| Receipt::CasterDepth {
            key: ShadowKey {
                light: 23,
                cascade: 3,
                layer,
            },
            atlas_id: 7,
            view: 27,
            size: [10, 10],
            clip_from_world: Mat4::IDENTITY.to_cols_array_2d(),
            state: ShadowState::Retained {
                source_render_frame,
            },
        };
        let pixel = UVec2::new(4, 1);
        plane.producer = Some(producer(3, 10));
        let probe = EditorProbe {
            point: Probe {
                mode: plane.mode,
                pixel,
            },
            pinned: true,
            displayed_frame: Some(11),
            producer: ProducerProbe::at(&frame, &plane, pixel),
        };
        plane.producer = Some(producer(3, 12));
        plane.source_frame = Some(12);
        let save = control(&frame, &plane, pixel, Some(probe), |_| None);
        assert!(save["target_pixel"].is_null());
        assert_eq!(save["producer_pixel"], serde_json::json!([6, 3]));
        assert_eq!(save["sample"]["status"], "ready");
        plane.producer = Some(producer(2, 12));
        for pinned in [true, false] {
            let probe = EditorProbe { pinned, ..probe };
            let save = control(&frame, &plane, pixel, Some(probe), |_| None);
            assert!(save["producer_pixel"].is_null());
            assert_eq!(save["sample"]["status"], "uncovered");
            assert_eq!(
                save["sample"]["reason"],
                "probe producer plane changed before capture"
            );
        }
    }

    #[test]
    fn a_valid_black_texel_and_unavailable_sources_remain_distinct() {
        let frame = test_frame(UVec2::ONE);
        let mut plane = Plane {
            mode: Mode::Ao,
            availability: Availability::READY,
            source_frame: Some(frame.frame),
            gi: None,
            terrain_source_availability: None,
            geometry: None,
            producer: None,
            words: vec![0, 0],
        };
        let sample = frame.sample(&plane, UVec2::ZERO);
        assert!(matches!(sample.value, Some(Value::Scalar(0.))));
        assert_eq!(sample.availability.status, Status::Ready);
        assert_eq!(
            *visualize(&frame, &plane, DisplayRanges::default()).get_pixel(0, 0),
            Rgba([0, 0, 0, 255])
        );
        for status in [Status::Disabled, Status::Pending, Status::Unsupported] {
            plane.availability = Availability::new(status, Some("source reason"));
            let sample = frame.sample(&plane, UVec2::ZERO);
            assert_eq!(sample.availability.status, status);
            assert!(sample.value.is_none());
            assert_ne!(
                *visualize(&frame, &plane, DisplayRanges::default()).get_pixel(0, 0),
                Rgba([0, 0, 0, 255])
            );
        }
    }
}
