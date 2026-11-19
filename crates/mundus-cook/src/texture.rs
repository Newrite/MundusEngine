use std::error::Error;
use std::fs::{self, File};
use std::io::{BufReader, Write};
use std::path::Path;

use image::{ImageFormat, ImageReader, Rgba, RgbaImage};
use mundus_world::TextureLayout;

pub fn convert_png(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    let reader = ImageReader::with_format(BufReader::new(File::open(source)?), ImageFormat::Png);
    let mut image = reader.decode()?.into_rgba8();
    let (width, height) = image.dimensions();
    let layout = TextureLayout::new(width, height).ok_or("invalid PNG texture dimensions")?;
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut output = tempfile::NamedTempFile::new_in(parent)?;

    let linear = std::array::from_fn(|byte| srgb_to_linear(byte as u8));
    output.write_all(image.as_raw())?;
    for mip in 1..layout.mip_count() {
        let tail = layout.tail(mip).expect("mip belongs to layout");
        image = downsample(&image, tail.width, tail.height, &linear);
        output.write_all(image.as_raw())?;
    }

    output.as_file().sync_all()?;
    output.persist(destination)?;
    println!(
        "Wrote {}×{} texture with {} mips and {} bytes",
        width,
        height,
        layout.mip_count(),
        layout.byte_len(),
    );
    Ok(())
}

fn downsample(source: &RgbaImage, width: u32, height: u32, linear: &[f32; 256]) -> RgbaImage {
    let (source_width, source_height) = source.dimensions();
    // Assign every input texel to a box even when a side has an odd extent.
    let edge = |coord: u32, source_len: u32, target_len: u32| -> u32 {
        (u64::from(coord) * u64::from(source_len) / u64::from(target_len)) as u32
    };
    RgbaImage::from_fn(width, height, |x, y| {
        let columns = edge(x, source_width, width)..edge(x + 1, source_width, width);
        let rows = edge(y, source_height, height)..edge(y + 1, source_height, height);
        let sample_count = (columns.len() * rows.len()) as f32;
        let mut rgb = [0.0; 3];
        let mut alpha = 0.0;
        for row in rows {
            for column in columns.clone() {
                let [red, green, blue, sample_alpha] = source.get_pixel(column, row).0;
                let sample_alpha = f32::from(sample_alpha) / 255.0;
                for (sum, channel) in rgb.iter_mut().zip([red, green, blue]) {
                    *sum += linear[usize::from(channel)] * sample_alpha;
                }
                alpha += sample_alpha;
            }
        }
        let [red, green, blue] = if alpha > 0.0 {
            rgb.map(|channel| linear_to_srgb(channel / alpha))
        } else {
            [0; 3]
        };
        Rgba([red, green, blue, quantize(alpha / sample_count)])
    })
}

fn srgb_to_linear(byte: u8) -> f32 {
    let value = f32::from(byte) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> u8 {
    let srgb = if value <= 0.0031308 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    quantize(srgb)
}

fn quantize(value: f32) -> u8 {
    (value * 255.0).round() as u8
}
