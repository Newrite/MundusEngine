use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use bevy::{
    app::AppExit, ecs::system::SystemParam, prelude::*,
    render::view::screenshot::ScreenshotCaptured,
};
use bevy_wilderness::streamed::SurfaceMaterial;
use mundus_records::{SpaceKey, TerrainKey, TerrainLayerKey};
use mundus_world::{NativeWorld, Pose, TerrainBrush, TerrainEdit, TerrainLayout, TerrainLod};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{contains_pixel_variation, terrain::TerrainView};
use crate::{editor::terrain::PackageTerrainEditor, pose, stream::Stream, terrain::TerrainStream};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    version: u32,
    terrain: TerrainKey,
    space: SpaceKey,
    samples: Vec<[i64; 2]>,
    steps: Vec<Operation>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Operation {
    Height {
        at: [i64; 2],
        radius: f32,
        delta: f32,
    },
    Smooth {
        at: [i64; 2],
        radius: f32,
        strength: f32,
    },
    Paint {
        at: [i64; 2],
        radius: f32,
        layer: TerrainLayerKey,
    },
    Undo,
    Redo,
    Save,
}

impl Operation {
    fn label(&self) -> &'static str {
        match self {
            Self::Height { .. } => "height",
            Self::Smooth { .. } => "smooth",
            Self::Paint { .. } => "paint",
            Self::Undo => "undo",
            Self::Redo => "redo",
            Self::Save => "save",
        }
    }
}

#[derive(Resource)]
pub(crate) struct PackageTerrainRoute {
    directory: PathBuf,
    recipe: Recipe,
    space: String,
    applied: usize,
    reported: bool,
    capture_pending: bool,
    capture: Option<Result<(), String>>,
    started: Instant,
}

impl PackageTerrainRoute {
    pub(crate) fn new(directory: &Path, index: &NativeWorld, editor: bool) -> io::Result<Self> {
        let recipe: Recipe =
            serde_json::from_slice(&fs::read(directory.join("terrain-steps.json"))?)?;
        if recipe.version != 1 || recipe.samples.is_empty() || (!editor && !recipe.steps.is_empty())
        {
            return Err(io::Error::other(
                "expected terrain route v1, at least one sample, and Editor for edits",
            ));
        }
        let space = index
            .space_id(&recipe.space)
            .ok_or_else(|| io::Error::other("unknown terrain route SpaceKey"))?
            .to_owned();
        Ok(Self {
            directory: directory.to_owned(),
            recipe,
            space,
            applied: 0,
            reported: false,
            capture_pending: false,
            capture: None,
            started: Instant::now(),
        })
    }

    pub(crate) fn camera(&self) -> Pose {
        pose(TerrainView::camera())
    }
    pub(crate) fn space(&self) -> &str {
        &self.space
    }

    fn screenshot(&mut self, commands: &mut Commands, name: &str) -> Result<bool, String> {
        if let Some(result) = self.capture.take() {
            return result.map(|()| true);
        }
        if !self.capture_pending {
            self.capture_pending = true;
            let path = self.directory.join(name);
            crate::main_view::screenshot(commands).observe(
                move |event: On<ScreenshotCaptured>, mut route: ResMut<Self>| {
                    route.capture_pending = false;
                    let result = event
                        .image
                        .clone()
                        .try_into_dynamic()
                        .map_err(|error| error.to_string())
                        .and_then(|image| {
                            let rgb = image.to_rgb8();
                            if !contains_pixel_variation(rgb.as_raw()) {
                                return Ok(false);
                            }
                            rgb.save(&path).map_err(|error| error.to_string())?;
                            Ok(true)
                        });
                    if result != Ok(false) {
                        route.capture = Some(result.map(|_| ()));
                    }
                },
            );
        }
        Ok(false)
    }
}

fn local(at: [i64; 2], origin: [i64; 2], layout: TerrainLayout) -> Result<[u32; 2], String> {
    let axis = |i: usize| {
        at[i]
            .checked_sub(origin[i])
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n < layout.dimensions[i])
            .ok_or_else(|| format!("sample {at:?} outside terrain"))
    };
    Ok([axis(0)?, axis(1)?])
}

#[derive(SystemParam)]
pub(crate) struct Witness<'w, 's> {
    meshes: Res<'w, crate::geometry::MeshStream>,
    textures: Res<'w, crate::texture::TextureStream>,
    editor: Option<ResMut<'w, PackageTerrainEditor>>,
    stream: ResMut<'w, Stream>,
    terrain: Res<'w, TerrainStream>,
    draw: Query<'w, 's, &'static MeshMaterial3d<SurfaceMaterial>>,
    materials: Res<'w, Assets<SurfaceMaterial>>,
    images: Res<'w, Assets<Image>>,
}

impl Witness<'_, '_> {
    // Sample all copies of the vertex, including the actual image attached to each draw.
    // Disk reads are bounded by one fine page and run only at route checkpoints.
    fn observe(&self, route: &PackageTerrainRoute) -> Result<Option<Vec<Value>>, String> {
        let space = &route.space;
        let room = self
            .stream
            .package_terrain(space)
            .ok_or("space has no installed terrain")?;
        if room.key != route.recipe.terrain {
            return Err("terrain key differs from route".into());
        }
        let layout = room.layout;
        let live = self.editor.as_ref().and_then(|e| e.terrain(space));
        let mut rows = Vec::new();
        for &at in &route.recipe.samples {
            let xy = local(at, room.cell_origin, layout)?;
            let counts = layout.page_counts();
            let axis = |i: usize| {
                xy[i].saturating_sub(1) / TerrainLayout::PAGE_CELLS
                    ..=(xy[i] / TerrainLayout::PAGE_CELLS).min(counts[i] - 1)
            };
            let mut copies = Vec::new();
            let mut first = None;
            for z in axis(1) {
                for x in axis(0) {
                    let coord = [x, z];
                    if self.terrain.level(space, coord) != Some(TerrainLod::Fine) {
                        return Ok(None);
                    }
                    let Some((entity, expected)) = self.terrain.binding(space, coord) else {
                        return Ok(None);
                    };
                    let Ok(binding) = self.draw.get(entity) else {
                        return Ok(None);
                    };
                    if binding.id() != expected {
                        return Ok(None);
                    }
                    let material = self
                        .materials
                        .get(binding.id())
                        .ok_or("unavailable wilderness material")?;
                    let (start, cells) = layout.page_cells(coord).ok_or("invalid terrain page")?;
                    let index = ((xy[1] - start[1]) * (cells[0] + 1) + xy[0] - start[0]) as usize;
                    let gpu = material
                        .extension
                        .vertex_sample(&self.images, index)
                        .ok_or("missing bound wilderness sample image")?;
                    let page = if let Some(grid) = live {
                        layout.build_page(grid, coord, TerrainLod::Fine)
                    } else {
                        let path = TerrainLayout::key(space, coord, TerrainLod::Fine);
                        let len = layout
                            .byte_len(coord, TerrainLod::Fine)
                            .ok_or("invalid fine page length")?;
                        let bytes = self
                            .stream
                            .mounted_assets()
                            .read_range(&path, 0..len)
                            .map_err(|e| e.to_string())?;
                        layout.decode_page(coord, TerrainLod::Fine, &bytes)
                    }
                    .map_err(|e| e.to_string())?;
                    let v = page.vertices.get(index).ok_or("missing fine vertex")?;
                    let xz = [v.position[0], v.position[2]];
                    let query = layout
                        .fine_surface_at(coord, &page, xz)
                        .ok_or("missing surface query")?;
                    if query.height != v.position[1]
                        || query.material != v.material
                        || live.is_some_and(|grid| grid.surface_at(xz) != Some(query))
                        || gpu.position != v.position
                        || gpu.normal != v.normal
                    {
                        return Err(format!(
                            "surface or bound image disagrees at {at:?}, page {coord:?}: {v:?}, image {:?} {:?}",
                            gpu.position, gpu.normal
                        ));
                    }
                    let layer = room
                        .palette
                        .get(&query.material)
                        .ok_or("missing terrain layer")?;
                    let value = json!({"at":at,"height":query.height,"normal":v.normal,"material":query.material,"layer":layer,"albedo":gpu.albedo});
                    if first.as_ref().is_some_and(|previous| previous != &value) {
                        return Err(format!("seam mismatch at {at:?}"));
                    }
                    first = Some(value);
                    copies.push(coord);
                }
            }
            let mut row = first.ok_or("no page contains the vertex")?;
            row["pages"] = json!(copies);
            rows.push(row);
        }
        Ok(Some(rows))
    }

    fn apply(&mut self, route: &PackageTerrainRoute, op: &Operation) -> Result<(), String> {
        let space = &route.space;
        let editor = self
            .editor
            .as_mut()
            .ok_or("route operation requires a writable package")?;
        let room = self
            .stream
            .package_terrain(space)
            .ok_or("missing terrain")?;
        let brush = |at, radius, edit| -> Result<TerrainBrush, String> {
            let local = local(at, room.cell_origin, room.layout)?;
            let [x, _, z] = editor
                .terrain(space)
                .and_then(|grid| grid.sample_position(local))
                .ok_or("missing brush target")?;
            Ok(TerrainBrush {
                center: [x, z],
                radius,
                edit,
            })
        };
        let brush = match op {
            Operation::Height { at, radius, delta } => {
                Some(brush(*at, *radius, TerrainEdit::Height { delta: *delta })?)
            }
            Operation::Smooth {
                at,
                radius,
                strength,
            } => Some(brush(
                *at,
                *radius,
                TerrainEdit::Smooth {
                    strength: *strength,
                },
            )?),
            Operation::Paint { at, radius, layer } => {
                let (&material, _) = room
                    .palette
                    .iter()
                    .find(|(_, key)| *key == layer)
                    .ok_or_else(|| format!("unknown terrain layer {layer}"))?;
                Some(brush(*at, *radius, TerrainEdit::Paint { material })?)
            }
            _ => None,
        };
        let changed = match (op, brush) {
            (_, Some(brush)) => editor.apply_brush(space, brush, &mut self.stream)?,
            (Operation::Undo, _) => editor.undo(&mut self.stream),
            (Operation::Redo, _) => editor.redo(&mut self.stream),
            (Operation::Save, _) => return editor.save(),
            _ => unreachable!(),
        };
        changed
            .then_some(())
            .ok_or_else(|| format!("{} changed no terrain samples", op.label()))
    }
}

pub(crate) fn record(
    mut commands: Commands,
    mut route: ResMut<PackageTerrainRoute>,
    mut witness: Witness,
    mut exit: MessageWriter<AppExit>,
) {
    let step = (|| -> Result<bool, String> {
        if route.started.elapsed() > Duration::from_secs(120) {
            return Err(format!(
                "terrain checkpoint {} timed out in {} (ready {}, edits {:?}, pages {:?})",
                route.applied,
                route.space,
                witness.stream.ready(&route.space),
                witness.terrain.edit_status(&route.space),
                witness.terrain.counts(&route.space)
            ));
        }
        if !witness.stream.ready(&route.space)
            || !witness.terrain.settled()
            || !witness.meshes.settled()
            || !witness.textures.settled()
        {
            return Ok(false);
        }
        if let Some(status) = witness.terrain.edit_status(&route.space) {
            if matches!(status.phase, "failed" | "held") {
                return Err(format!("terrain edit {}", status.phase));
            }
            if status.published != status.epoch {
                return Ok(false);
            }
        }
        let previous = route.applied.checked_sub(1).map(|i| &route.recipe.steps[i]);
        if matches!(previous, Some(Operation::Save)) {
            match witness.editor.as_ref().and_then(|e| e.save_finished()) {
                None => return Ok(false),
                Some(Err(e)) => return Err(e.clone()),
                Some(Ok(())) => {}
            }
        }
        if !route.reported {
            let Some(samples) = witness.observe(&route)? else {
                return Ok(false);
            };
            println!(
                "TERRAIN_EDIT_RECEIPT {}",
                json!({"op":previous.map_or("baseline", Operation::label),"index":route.applied,"samples":samples})
            );
            route.reported = true;
        }
        if route.applied == 0 {
            if !route.screenshot(&mut commands, "terrain-before.png")? {
                return Ok(false);
            }
            if route.recipe.steps.is_empty() {
                fs::copy(
                    route.directory.join("terrain-before.png"),
                    route.directory.join("terrain-after.png"),
                )
                .map_err(|e| e.to_string())?;
                return Ok(true);
            }
        } else if route.applied == route.recipe.steps.len() {
            return route.screenshot(&mut commands, "terrain-after.png");
        }
        witness.apply(&route, &route.recipe.steps[route.applied])?;
        route.applied += 1;
        route.reported = false;
        Ok(false)
    })();
    match step {
        Ok(true) => {
            exit.write(AppExit::Success);
        }
        Err(e) => {
            error!("installed terrain route: {e}");
            exit.write(AppExit::error());
        }
        Ok(false) => {}
    }
}
