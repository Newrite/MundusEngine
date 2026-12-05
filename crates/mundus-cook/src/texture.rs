use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, Write};
use std::path::Path;

use image::{ImageFormat, ImageReader, Rgba, RgbaImage};
use mundus_world::{TextureFormat, TextureLayout};

pub fn convert_png(
    source: &Path,
    destination: &Path,
    format: TextureFormat,
) -> Result<(), Box<dyn Error>> {
    let (image, layout) = decode_png_texture(BufReader::new(File::open(source)?), format)?;
    let (width, height) = image.dimensions();
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut output = tempfile::NamedTempFile::new_in(parent)?;

    write_mips(&mut output, image, layout, format)?;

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

pub(crate) fn decode_png_texture(
    reader: impl BufRead + Seek,
    format: TextureFormat,
) -> io::Result<(RgbaImage, TextureLayout)> {
    decode_png_texture_with_limit(reader, format, image::Limits::default().max_alloc)
}

pub(crate) fn decode_png_texture_with_limit(
    reader: impl BufRead + Seek,
    format: TextureFormat,
    max_alloc: Option<u64>,
) -> io::Result<(RgbaImage, TextureLayout)> {
    let mut reader = ImageReader::with_format(reader, ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_alloc = max_alloc;
    reader.limits(limits);
    let mut image = reader
        .decode()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
        .into_rgba8();
    let (width, height) = image.dimensions();
    let layout = TextureLayout::with_format(width, height, format).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "invalid PNG texture dimensions")
    })?;
    if format == TextureFormat::NormalXy {
        // The shader reconstructs +Z from the two stored tangent-space components.
        for pixel in image.pixels_mut() {
            let [r, g, b, _] = pixel.0;
            let normal = [r, g, b].map(|byte| f32::from(byte) / 127.5 - 1.);
            if normal[2] < -1. / 255. {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a two-component normal map requires positive tangent-space Z",
                ));
            }
            *pixel = normal_pixel(normal);
        }
    }
    Ok((image, layout))
}

pub(crate) fn write_mips(
    output: &mut impl Write,
    mut image: RgbaImage,
    layout: TextureLayout,
    format: TextureFormat,
) -> std::io::Result<()> {
    let linear = std::array::from_fn(|byte| srgb_to_linear(byte as u8));
    write_level(output, &image, format)?;
    for mip in 1..layout.mip_count() {
        let tail = layout.tail(mip).expect("mip belongs to layout");
        image = downsample(&image, tail.width, tail.height, &linear, format);
        write_level(output, &image, format)?;
    }
    Ok(())
}

fn write_level(
    output: &mut impl Write,
    image: &RgbaImage,
    format: TextureFormat,
) -> std::io::Result<()> {
    if format == TextureFormat::NormalXy {
        // Reuse a row buffer instead of issuing a write for every pixel.
        let mut row = Vec::with_capacity(image.width() as usize * 2);
        for pixels in image.rows() {
            row.clear();
            for pixel in pixels {
                row.extend_from_slice(&pixel.0[..2]);
            }
            output.write_all(&row)?;
        }
    } else {
        output.write_all(image.as_raw())?;
    }
    Ok(())
}

fn normal_pixel(v: [f32; 3]) -> Rgba<u8> {
    let length = v.into_iter().map(|x| x * x).sum::<f32>().sqrt();
    let normal = if length > 1e-6 {
        v.map(|x| x / length)
    } else {
        [0., 0., 1.]
    };
    let [x, y, z] = normal.map(|v| quantize(v * 0.5 + 0.5));
    Rgba([x, y, z, 255])
}

fn downsample(
    source: &RgbaImage,
    width: u32,
    height: u32,
    linear: &[f32; 256],
    format: TextureFormat,
) -> RgbaImage {
    let (source_width, source_height) = source.dimensions();
    // Assign every input texel to a box even when a side has an odd extent.
    let edge = |coord: u32, source_len: u32, target_len: u32| -> u32 {
        (u64::from(coord) * u64::from(source_len) / u64::from(target_len)) as u32
    };
    RgbaImage::from_fn(width, height, |x, y| {
        let columns = edge(x, source_width, width)..edge(x + 1, source_width, width);
        let rows = edge(y, source_height, height)..edge(y + 1, source_height, height);
        let sample_count = (columns.len() * rows.len()) as f32;
        if format != TextureFormat::BaseColorSrgb {
            let mut sum = [0u32; 4];
            for row in rows {
                for column in columns.clone() {
                    for (total, byte) in sum.iter_mut().zip(source.get_pixel(column, row).0) {
                        *total += u32::from(byte);
                    }
                }
            }
            let mean = sum.map(|sum| sum as f32 / sample_count);
            return match format {
                TextureFormat::MetallicRoughness => Rgba(mean.map(|byte| byte.round() as u8)),
                TextureFormat::NormalXy => {
                    let [r, g, b, _] = mean;
                    normal_pixel([r, g, b].map(|byte| byte / 127.5 - 1.))
                }
                TextureFormat::BaseColorSrgb => unreachable!(),
            };
        }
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

pub(crate) fn srgb_to_linear(byte: u8) -> f32 {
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
