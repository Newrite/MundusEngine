//! One requested flight row, sampled after both environment filters and before the next sky writer.
use super::Surface;
use crate::route::TerrainFlightRoute;
use bevy::{
    pbr::{
        AtmosphereEnvironmentReuse,
        generate::{AtmosphereFilterReadback, RenderEnvironmentMap, filtering_system},
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems, renderer::RenderContext,
        sync_world::RenderEntity, view::ExtractedView,
    },
};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

struct LayerSet {
    name: &'static str,
    level: u32,
    width: u32,
    offset: u64,
    pitch: u32,
}

struct Sample {
    mapped: wgpu::Buffer,
    sets: Vec<LayerSet>,
    manifest: Value,
}

type Completion = Arc<OnceLock<Result<Sample, String>>>;

#[derive(Resource)]
struct Request {
    row: u64,
    eye: Option<Entity>,
    attempted: bool,
    done: Completion,
}

pub(crate) struct Receipt {
    row: u64,
    directory: PathBuf,
    done: Completion,
}

pub(crate) fn install(app: &mut App, directory: &Path, row: u64) -> Receipt {
    let done = Arc::new(OnceLock::new());
    app.init_resource::<AtmosphereFilterReadback>();
    app.sub_app_mut(RenderApp)
        .init_resource::<AtmosphereFilterReadback>()
        .insert_resource(Request {
            row,
            eye: None,
            attempted: false,
            done: done.clone(),
        })
        .add_systems(ExtractSchedule, select_row)
        .add_systems(
            Render,
            capture
                .after(filtering_system)
                .before(RenderSystems::Render),
        );
    Receipt {
        row,
        directory: directory.join(format!("atmosphere-diffuse-row-{row}")),
        done,
    }
}

fn select_row(
    route: Extract<Res<TerrainFlightRoute>>,
    surface: Extract<Option<Res<Surface>>>,
    cameras: Extract<Query<&RenderEntity>>,
    mut request: ResMut<Request>,
    mut proof: ResMut<AtmosphereFilterReadback>,
) {
    proof.requested = !request.attempted && request.row == route.recorded_rows();
    if proof.requested {
        request.eye = surface
            .as_ref()
            .and_then(|s| cameras.get(s.main_camera).ok())
            .map(RenderEntity::id);
    }
}

fn capture(
    mut request: ResMut<Request>,
    proof: Res<AtmosphereFilterReadback>,
    cache: Res<AtmosphereEnvironmentReuse>,
    eyes: Query<(&RenderEnvironmentMap, &ExtractedView)>,
    mut context: RenderContext,
) {
    if !proof.requested || request.attempted {
        return;
    }
    request.attempted = true;
    let result = (|| {
        let owner = request.eye.ok_or("main camera has no render entity")?;
        let (map, view) = eyes
            .get(owner)
            .map_err(|_| "main eye has no generated environment map")?;
        let source = cache
            .preceding_source(owner, map.environment_map.texture.id())
            .ok_or("preceding atmosphere writer or source identity unavailable")?;
        let filter = proof
            .actual_filter(owner, source.filter_epoch, map)
            .ok_or("complete filter and current GPU bindings unavailable")?;
        let lights: Vec<_> = source
            .directional_lights
            .iter()
            .map(|bits| {
                let v = bits.map(f32::from_bits);
                json!({"dir_to_light": &v[..3], "linear_rgb": &v[3..]})
            })
            .collect();
        let mut manifest = json!({
            "row": request.row, "filter_epoch": source.filter_epoch, "source_epoch": source.source_epoch,
            "source_age_epochs": source.filter_epoch - source.source_epoch, "source_generation": source.generation,
            "source_eye": source.world_position, "current_eye": view.world_from_view.translation().to_array(),
            "directional_lights": lights, "actual_filter": filter, "filter_action": cache.actions()[1],
            "format": "rgba16float_le", "face_order": ["+X", "-X", "+Y", "-Y", "+Z", "-Z"],
            "owner_render_entity": owner.to_bits(),
        });
        let device = context.render_device().wgpu_device();
        let mut bytes = 0u64;
        let mut sets = Vec::new();
        let maps = [
            ("source", &map.environment_map.texture, 1),
            ("diffuse", &map.diffuse_map.texture, 1),
            (
                "specular",
                &map.specular_map.texture,
                map.specular_map.texture.mip_level_count(),
            ),
        ];
        for (name, tex, levels) in maps {
            if tex.format() != wgpu::TextureFormat::Rgba16Float
                || tex.width() != tex.height()
                || tex.depth_or_array_layers() != 6
                || !tex.usage().contains(wgpu::TextureUsages::COPY_SRC)
            {
                return Err(format!(
                    "{name} is not a copyable square six-face RGBA16F texture"
                ));
            }
            for level in 0..levels {
                let width = (tex.width() >> level).max(1);
                let pitch = (width * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
                sets.push(LayerSet {
                    name,
                    level,
                    width,
                    offset: bytes,
                    pitch,
                });
                bytes += u64::from(pitch) * u64::from(width) * 6;
            }
        }
        if bytes > device.limits().max_buffer_size {
            return Err(format!(
                "requested {bytes} byte readback exceeds device limit"
            ));
        }
        let mapped = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("atmosphere filter evidence"),
            size: bytes,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let encoder = context.command_encoder();
        let mut parts = sets.iter();
        for (_, tex, levels) in maps {
            for _ in 0..levels {
                let set = parts.next().unwrap();
                let mut input = tex.as_image_copy();
                input.mip_level = set.level;
                encoder.copy_texture_to_buffer(
                    input,
                    wgpu::TexelCopyBufferInfo {
                        buffer: &mapped,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: set.offset,
                            bytes_per_row: Some(set.pitch),
                            rows_per_image: Some(set.width),
                        },
                    },
                    wgpu::Extent3d {
                        width: set.width,
                        height: set.width,
                        depth_or_array_layers: 6,
                    },
                );
            }
        }
        manifest["textures"] = json!(
            sets.iter()
                .map(|s| json!({"name": s.name, "mip":s.level, "size":s.width}))
                .collect::<Vec<_>>()
        );
        let sample = Sample {
            mapped: mapped.clone(),
            sets,
            manifest,
        };
        let done = request.done.clone();
        encoder.map_buffer_on_submit(&mapped, wgpu::MapMode::Read, .., move |r| {
            let _ = done.set(r.map(|()| sample).map_err(|e| e.to_string()));
        });
        Ok(())
    })();
    if let Err(error) = result {
        let _ = request.done.set(Err(error));
    }
}

impl Receipt {
    pub(crate) fn save(self) -> io::Result<()> {
        let sample = self
            .done
            .get()
            .ok_or_else(|| {
                io::Error::other(format!(
                    "atmosphere row {} did not complete readback",
                    self.row
                ))
            })?
            .as_ref()
            .map_err(|e| io::Error::other(e.clone()))?;
        let data = sample
            .mapped
            .slice(..)
            .get_mapped_range()
            .map_err(io::Error::other)?;
        fs::create_dir(&self.directory)?;
        for set in &sample.sets {
            let name = if set.name == "specular" {
                format!("specular-mip-{}.rgba16f", set.level)
            } else {
                format!("{}.rgba16f", set.name)
            };
            let mut out = BufWriter::new(File::create(self.directory.join(name))?);
            let start = set.offset as usize;
            let pitch = set.pitch as usize;
            let row = set.width as usize * 8;
            for i in 0..(6 * set.width as usize) {
                out.write_all(&data[start + i * pitch..start + i * pitch + row])?;
            }
            out.flush()?;
        }
        drop(data);
        sample.mapped.unmap();
        fs::write(
            self.directory.join("manifest.json"),
            serde_json::to_vec_pretty(&sample.manifest)?,
        )
    }
}
