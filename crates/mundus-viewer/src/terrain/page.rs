use super::{Request, TerrainAppearance, clumps, compact, coverage};
use crate::{
    config::TerrainGrass,
    environment::{self, GrassCounts},
    residency,
};
use bevy::camera::primitives::{Aabb, MeshAabb};
use bevy::{
    asset::RenderAssetUsages, math::VectorSpace, mesh::Indices, prelude::*,
    render::render_resource::PrimitiveTopology,
};
use mundus_vfs::Vfs;
use mundus_world::{
    Bounds, GrassPatch, GrassPatchIndex, Terrain, TerrainGeometrySnapshot, TerrainLayout,
    TerrainLod, TerrainPage, TerrainTile,
};
use std::sync::Arc;

// Three vertices, each with an f32 position and normal.
const GRASS_BLADE_BYTES: u64 = 3 * (12 + 12);

pub(super) struct OverviewMesh {
    pub compact: Option<compact::Page>,
    pub mesh: Mesh,
    pub bytes: u64,
    pub bounds: Aabb,
}
pub(super) type OverviewRead = (Result<OverviewMesh, String>, Option<u64>);

pub(crate) enum PageData {
    Cooked,
    Authoring(Terrain),
    Editor,
}

pub(crate) struct PageSource {
    pub layout: TerrainLayout,
    data: PageData,
    patches: GrassPatchIndex,
    clumps: bool,
    compact: Option<Arc<compact::Templates>>,
    blade_fade: Option<[f32; 2]>,
    pub bounds: Bounds,
    pub full_coarse_gpu: u128,
    coarse: [[Cost; 2]; 2],
    pub coarse_read: u64,
    pub(super) coarse_gpu: u64,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Cost {
    pub logical: u64,
    pub read: u64,
    pub gpu: u64,
}

impl PageSource {
    pub(crate) fn new(
        layout: TerrainLayout,
        data: PageData,
        patches: Vec<GrassPatch>,
        bounds: Bounds,
    ) -> Self {
        let mut source = Self {
            layout,
            data,
            patches: GrassPatchIndex::new(patches),
            clumps: false,
            compact: None,
            blade_fade: None,
            bounds,
            full_coarse_gpu: 0,
            coarse: default(),
            coarse_read: 0,
            coarse_gpu: 0,
        };
        source.refresh_coarse_cost();
        source
    }

    fn refresh_coarse_cost(&mut self) {
        // The four possible shapes include thin partial pages, which can
        // cost more than a full page because of their different triangulation.
        let [nx, nz] = self.layout.page_counts();
        self.coarse =
            [0, nx - 1].map(|x| [0, nz - 1].map(|z| self.surface_cost([x, z], TerrainLod::Coarse)));
        self.full_coarse_gpu = 0;
        self.coarse_read = 0;
        self.coarse_gpu = 0;
        for (x, cols) in [nx - 1, 1].into_iter().enumerate() {
            for (z, rows) in [nz - 1, 1].into_iter().enumerate() {
                let cost = self.coarse[x][z];
                self.coarse_read = self.coarse_read.max(cost.read);
                self.coarse_gpu = self.coarse_gpu.max(cost.gpu);
                self.full_coarse_gpu += u128::from(cols) * u128::from(rows) * u128::from(cost.gpu);
            }
        }
    }

    pub(crate) fn enable_grass_geometry(&mut self, templates: Option<Arc<compact::Templates>>) {
        if self.clumps {
            return;
        }
        self.clumps = true;
        self.compact = templates;
        self.refresh_coarse_cost();
    }

    fn surface_coverage(&self) -> bool {
        self.compact
            .as_ref()
            .is_some_and(|t| t.surface_mask_fraction.is_some())
    }

    fn surface_vertex_bytes(&self) -> u64 {
        40 + 8 * u64::from(self.surface_coverage())
    }

    pub(super) fn replace_surface(
        &self,
        entity: Entity,
        mesh: &Handle<Mesh>,
        lod: TerrainLod,
        commands: &mut Commands,
    ) {
        let mut draw = commands.entity(entity);
        draw.insert(Mesh3d(mesh.clone()));
        if self.surface_coverage() {
            match lod {
                TerrainLod::Fine => {
                    let end = self.blade_fade.map_or(-1., |[_, end]| end);
                    draw.insert(bevy::mesh::MeshTag::with_type::<super::GrassMaterial>(
                        end.to_bits(),
                    ));
                }
                TerrainLod::Coarse => {
                    draw.remove::<bevy::mesh::MeshTag>();
                }
            }
        }
    }

    pub(crate) fn enable_blade_fade(&mut self, range: [f32; 2], detail_radius: f32) {
        let cap = if self.local() {
            detail_radius.min((2.0 * self.page_width()) as f32)
        } else {
            detail_radius
        };
        let [start, end] = range;
        let end_cap = end.min(cap);
        self.blade_fade = Some([start * (end_cap / end), end_cap]);
    }

    pub(super) fn blade_fade(&self) -> Option<[f32; 2]> {
        self.blade_fade
    }

    fn blade_bytes(&self) -> u64 {
        GRASS_BLADE_BYTES + u64::from(self.blade_fade.is_some()) * (3 * 8)
    }

    fn clump_grid(&self, tile: TerrainTile) -> Option<(clumps::Grid, Bounds)> {
        if !self.clumps || tile.level > clumps::MAX_LEVEL {
            return None;
        }
        let [first, end] = self.layout.tile_page_rect(tile)?;
        let first_world = self.layout.page_bounds(first)?[0];
        let end_world = self.layout.page_bounds(end.map(|i| i - 1))?[1];
        let first = first.map(|i| i * TerrainLayout::PAGE_CELLS);
        let end = std::array::from_fn(|axis| {
            end[axis]
                .saturating_mul(TerrainLayout::PAGE_CELLS)
                .min(self.layout.dimensions[axis] - 1)
        });
        Some((
            clumps::Grid::new(
                self.layout,
                [first, end],
                [first_world, end_world],
                tile.level,
                self.compact.is_some(),
            ),
            self.bounds,
        ))
    }
    pub(super) fn coarse_cost(&self, coord: [u32; 2]) -> Cost {
        let [nx, nz] = self.layout.page_counts();
        self.coarse[usize::from(coord[0] == nx - 1)][usize::from(coord[1] == nz - 1)]
    }

    pub(super) fn local(&self) -> bool {
        self.layout.requires_overview()
    }

    fn page_width(&self) -> f64 {
        f64::from(self.layout.spacing) * f64::from(TerrainLayout::PAGE_CELLS)
    }

    pub(super) fn center(&self, eye: Vec2) -> [u32; 2] {
        let counts = self.layout.page_counts();
        std::array::from_fn(|i| {
            let offset = f64::from(eye[i]) - f64::from(self.layout.origin[i]);
            (offset / self.page_width())
                .floor()
                .clamp(0., f64::from(counts[i] - 1)) as u32
        })
    }

    pub(super) fn window(&self, center: [u32; 2], radius: u32) -> impl Iterator<Item = [u32; 2]> {
        let counts = self.layout.page_counts();
        let axis = |i: usize| {
            center[i].saturating_sub(radius)..=center[i].saturating_add(radius).min(counts[i] - 1)
        };
        let columns = axis(0);
        axis(1).flat_map(move |z| columns.clone().map(move |x| [x, z]))
    }

    pub(super) fn index(&self, coord: [u32; 2]) -> Option<usize> {
        let [w, h] = self.layout.page_counts();
        (coord[0] < w && coord[1] < h)
            .then(|| (u64::from(coord[1]) * u64::from(w) + u64::from(coord[0])) as usize)
    }
    pub(super) fn is_cooked(&self) -> bool {
        matches!(self.data, PageData::Cooked)
    }
    pub(super) fn is_editor(&self) -> bool {
        matches!(self.data, PageData::Editor)
    }
    pub fn page_count(&self) -> u64 {
        let [x, z] = self.layout.page_counts();
        u64::from(x) * u64::from(z)
    }
    fn surface_cost(&self, coord: [u32; 2], lod: TerrainLod) -> Cost {
        let logical = self
            .layout
            .byte_len(coord, lod)
            .expect("valid page address");
        let read = if !matches!(self.data, PageData::Cooked) {
            0
        } else {
            Vfs::range_read_bound(0..logical, logical).expect("whole page range")
        };
        let (_, [w, d]) = self.layout.page_cells(coord).expect("valid page");
        // Euler's formula for a triangulated disk with all perimeter vertices.
        let vertices = logical / 18;
        let triangles = 2 * vertices - 2 * u64::from(w + d) - 2;
        Cost {
            logical,
            read,
            gpu: vertices * self.surface_vertex_bytes()
                + triangles * 12
                + if lod == TerrainLod::Coarse || self.blade_fade.is_some() {
                    self.clump_reservation(0)
                } else {
                    0
                },
        }
    }

    fn clump_reservation(&self, level: u8) -> u64 {
        if self.clumps && level <= clumps::MAX_LEVEL {
            if self.compact.is_some() {
                compact::reservation()
            } else {
                clumps::RESERVATION
            }
        } else {
            0
        }
    }
    pub(super) fn fine_cost(&self, coord: [u32; 2], grass_limit: usize) -> Cost {
        let mut cost = self.surface_cost(coord, TerrainLod::Fine);
        let grass = environment::grass_candidates(
            &self.patches,
            self.layout.page_bounds(coord).expect("valid page"),
            grass_limit,
        );
        cost.gpu += grass as u64 * self.blade_bytes();
        cost
    }
    pub(super) fn build(
        &self,
        vfs: Arc<Vfs>,
        r: &Request,
        snapshot: Option<Result<Arc<TerrainGeometrySnapshot>, String>>,
        appearance: Option<&TerrainAppearance>,
        grass_limit: usize,
    ) -> (Result<Built, String>, u64) {
        let page = match &self.data {
            PageData::Editor => (
                snapshot
                    .expect("editor page admitted with live snapshot")
                    .and_then(|p| p.build(0).map_err(|e| e.to_string())),
                0,
            ),
            PageData::Authoring(terrain) => (
                self.layout
                    .build_page(terrain, r.coord, r.lod)
                    .map_err(|e| e.to_string()),
                0,
            ),
            PageData::Cooked => {
                let key = TerrainLayout::key(&r.space, r.coord, r.lod);
                let len = r.cost.logical;
                let read = {
                    #[cfg(feature = "tracy")]
                    let _zone = info_span!("streaming.worker.terrain.read").entered();
                    match residency::read_range(&vfs, &key, 0..len, len, r.cost.read) {
                        Ok(read) => read,
                        Err(e) => return (Err(format!("{key}: {e}")), 0),
                    }
                };
                #[cfg(feature = "tracy")]
                let _zone = info_span!("streaming.worker.terrain.decode").entered();
                (
                    self.layout
                        .decode_page(r.coord, r.lod, &read.bytes)
                        .map_err(|e| format!("{key}: {e}")),
                    read.payload_bytes_read,
                )
            }
        };
        (
            page.0
                .and_then(|page| self.build_meshes(page, r, appearance, grass_limit)),
            page.1,
        )
    }
    fn build_meshes(
        &self,
        page: TerrainPage,
        r: &Request,
        appearance: Option<&TerrainAppearance>,
        grass_limit: usize,
    ) -> Result<Built, String> {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.worker.terrain.mesh").entered();
        if page
            .vertices
            .iter()
            .any(|v| !self.bounds.contains(v.position))
        {
            return Err(format!(
                "terrain page {:?} is outside space {}",
                r.coord, r.space
            ));
        }
        let mut grass = Vec::new();
        let counts = if r.lod == TerrainLod::Fine {
            environment::grass(
                &self.patches,
                self.layout.page_bounds(r.coord).expect("valid page"),
                r.coord,
                grass_limit,
                self.blade_fade.is_some(),
                |xz| self.layout.fine_surface_at(r.coord, &page, xz),
                |mesh, material| grass.push((mesh, material)),
            )
        } else {
            GrassCounts::default()
        };
        let tile = TerrainTile {
            level: 0,
            coord: r.coord,
        };
        let grid = self.page_clump_grid(tile, r.lod);
        let (grid, compact) = self.grass_geometry(
            &page,
            grid,
            appearance,
            (r.lod == TerrainLod::Fine)
                .then_some(self.blade_fade)
                .flatten(),
        );
        let (mesh, surface_bytes, clumps) = self.surface(page, appearance, grid, compact.as_ref());
        if r.lod == TerrainLod::Coarse || self.blade_fade.is_some() {
            self.note_grass(&r.space, tile, clumps, compact.as_ref());
        }
        let bytes = surface_bytes
            + compact.as_ref().map_or(0, compact::Page::bytes)
            + counts.blades as u64 * self.blade_bytes();
        if bytes > r.cost.gpu {
            return Err("terrain page exceeded its GPU reservation".into());
        }
        Ok(Built {
            compact,
            mesh,
            grass,
            counts,
            bytes,
        })
    }

    fn grass_geometry(
        &self,
        page: &TerrainPage,
        grid: Option<(clumps::Grid, Bounds)>,
        appearance: Option<&TerrainAppearance>,
        fade: Option<[f32; 2]>,
    ) -> (Option<(clumps::Grid, Bounds)>, Option<compact::Page>) {
        let Some(templates) = &self.compact else {
            return (grid, None);
        };
        let compact = grid.and_then(|(grid, bounds)| {
            compact::Page::build(
                page,
                grid,
                &self.patches,
                appearance?.grass?.strength,
                bounds,
                fade,
                templates.clone(),
            )
        });
        (None, compact)
    }

    fn page_clump_grid(
        &self,
        tile: TerrainTile,
        lod: TerrainLod,
    ) -> Option<(clumps::Grid, Bounds)> {
        if lod == TerrainLod::Coarse || self.blade_fade.is_some() {
            self.clump_grid(tile)
        } else {
            None
        }
    }

    pub(super) fn overview_cost(&self, tile: TerrainTile) -> Option<Cost> {
        if tile.level == 0 {
            return Some(self.coarse_cost(tile.coord));
        }
        let logical = self.layout.tile_byte_len(tile)?;
        let read = if matches!(self.data, PageData::Cooked) {
            Vfs::range_read_bound(0..logical, logical)?
        } else {
            0
        };
        // A triangulated disk has fewer than two triangles per vertex.
        let gpu = logical / 18 * (self.surface_vertex_bytes() + 2 * 12)
            + self.clump_reservation(tile.level);
        Some(Cost { logical, read, gpu })
    }

    fn note_grass(
        &self,
        space: &str,
        tile: TerrainTile,
        count: usize,
        compact: Option<&compact::Page>,
    ) {
        if self.compact.is_some() {
            debug!(target: "mundus_grass_compact", event="build", space, level=tile.level, x=tile.coord[0], z=tile.coord[1], roots=compact.map_or(0, compact::Page::count), reserved_bytes=self.clump_reservation(tile.level), draw_bytes=compact.map_or(0, compact::Page::bytes));
            return;
        }
        let reservation = self.clump_reservation(tile.level);
        if reservation != 0 {
            debug!(
                target: "mundus_grass_clumps",
                space, level = tile.level, x = tile.coord[0], z = tile.coord[1], count,
                reserved_bytes = reservation, mesh_bytes = count as u64 * clumps::BYTES_PER_CLUMP,
                "built terrain grass clumps"
            );
        }
    }

    pub(super) fn build_overview(
        &self,
        vfs: &Vfs,
        space: &str,
        key: super::cover::CoverTile,
        cost: Cost,
        snapshot: Option<Result<Arc<TerrainGeometrySnapshot>, String>>,
        appearance: Option<&TerrainAppearance>,
    ) -> OverviewRead {
        let tile = key.tile;
        let mut read_bytes = Some(0);
        let result = (|| {
            let page = match &self.data {
                PageData::Cooked => {
                    let path = TerrainLayout::tile_key(space, tile);
                    read_bytes = None;
                    let read =
                        residency::read_range(vfs, &path, 0..cost.logical, cost.logical, cost.read)
                            .map_err(|e| format!("{path}: {e}"))?;
                    read_bytes = Some(read.payload_bytes_read);
                    if tile.level == 0 {
                        self.layout
                            .decode_page(tile.coord, TerrainLod::Coarse, &read.bytes)
                    } else {
                        self.layout.decode_tile(tile, key.stitch_mask, &read.bytes)
                    }
                    .map_err(|e| format!("{path}: {e}"))?
                }
                PageData::Authoring(t) => if tile.level == 0 {
                    self.layout.build_page(t, tile.coord, TerrainLod::Coarse)
                } else {
                    self.layout.build_tile(t, tile, key.stitch_mask)
                }
                .map_err(|e| e.to_string())?,
                PageData::Editor => snapshot
                    .expect("editor overview admitted with snapshot")?
                    .build(key.stitch_mask)
                    .map_err(|e| e.to_string())?,
            };
            if page
                .vertices
                .iter()
                .any(|v| !self.bounds.contains(v.position))
            {
                return Err(format!("terrain tile {tile:?} is outside space {space}"));
            }
            let (grid, compact) =
                self.grass_geometry(&page, self.clump_grid(tile), appearance, None);
            let (mesh, surface_bytes, clumps) =
                self.surface(page, appearance, grid, compact.as_ref());
            self.note_grass(space, tile, clumps, compact.as_ref());
            let bytes = surface_bytes + compact.as_ref().map_or(0, compact::Page::bytes);
            if bytes > cost.gpu {
                return Err("overview exceeded its GPU reservation".into());
            }
            let bounds = mesh
                .get_aabb()
                .filter(|a| a.center.is_finite() && a.half_extents.is_finite())
                .ok_or_else(|| format!("unrepresentable terrain overview bounds {tile:?}"))?;
            Ok(OverviewMesh {
                compact,
                mesh,
                bytes,
                bounds,
            })
        })();
        (result, read_bytes)
    }

    fn surface(
        &self,
        page: TerrainPage,
        appearance: Option<&TerrainAppearance>,
        grid: Option<(clumps::Grid, Bounds)>,
        compact: Option<&compact::Page>,
    ) -> (Mesh, u64, usize) {
        let coverage = self
            .surface_coverage()
            .then(|| coverage::CardArea::new(&page, compact));
        surface_mesh(page, appearance, &self.patches, grid, coverage)
    }
}

fn surface_mesh(
    mut page: TerrainPage,
    appearance: Option<&TerrainAppearance>,
    patches: &GrassPatchIndex,
    clump_grid: Option<(clumps::Grid, Bounds)>,
    coverage: Option<coverage::CardArea>,
) -> (Mesh, u64, usize) {
    let mut positions = Vec::with_capacity(page.vertices.len());
    let mut normals = Vec::with_capacity(page.vertices.len());
    let mut colors = Vec::with_capacity(page.vertices.len());
    let mut moments = coverage
        .as_ref()
        .map(|_| vec![[0.; 2]; page.vertices.len()]);
    let grass = appearance.and_then(|appearance| appearance.grass);
    for (index, v) in page.vertices.iter().enumerate() {
        positions.push(v.position);
        normals.push(v.normal);
        let override_color = appearance
            .and_then(|appearance| appearance.colors.get(&v.material))
            .copied();
        let base_color = override_color.unwrap_or_else(|| {
            let hue = (f32::from(v.material) * 137.508 + 107.) % 360.;
            Color::hsl(hue, 0.42, 0.43).to_linear().to_f32_array()
        });
        colors.push(grass.map_or(base_color, |style| {
            turf_color(
                patches,
                style,
                [v.position[0], v.position[2]],
                v.material,
                base_color,
                moments.as_mut().map(|uv| &mut uv[index][0]),
            )
        }));
    }
    if let (Some(area), Some(moments)) = (&coverage, &mut moments) {
        coverage::finish(&page, patches, area, moments);
    }
    let first = positions.len() as u32;
    let count = if let Some((grid, bounds)) = clump_grid
        && let Some(style) = grass
    {
        clumps::emit(&page, grid, patches, bounds, style.strength, |clump| {
            positions.extend(clump.positions.map(|position| position.to_array()));
            normals.extend(clump.normals.map(|normal| normal.to_array()));
            colors.extend(clump.colors);
        })
    } else {
        0
    };
    for i in 0..count as u32 {
        let base = first + i * clumps::VERTICES_PER_CLUMP as u32;
        page.indices
            .extend(clumps::INDICES.map(|index| base + index));
    }
    let index_bytes = page.indices.len() as u64 * 4;
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
    .with_inserted_attribute(Mesh::ATTRIBUTE_COLOR, colors)
    .with_inserted_indices(Indices::U32(page.indices));
    if let Some(moments) = moments {
        debug_assert_eq!(count, 0, "surface coverage requires separate compact cards");
        mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, moments);
    }
    let bytes = mesh.get_vertex_buffer_size() as u64 + index_bytes;
    (mesh, bytes, count)
}

fn turf_color(
    patches: &GrassPatchIndex,
    style: TerrainGrass,
    xz: [f32; 2],
    material: u16,
    base: [f32; 4],
    mut authored_area: Option<&mut f32>,
) -> [f32; 4] {
    // Blend across authored rectangular edges, including when they coincide
    // with the terrain grid. Sample the same footprint for every LOD.
    let bounds = [xz.map(|x| x - 16.0), xz.map(|x| x + 16.0)];
    let mut density_area = 0.0;
    let mut color = [0.0; 3];
    patches.for_each_clip(bounds, |clip| {
        let patch = clip.patch;
        if patch.terrain_materials.is_empty()
            || patch.terrain_materials.binary_search(&material).is_ok()
        {
            if let Some(area) = authored_area.as_deref_mut()
                && (0..2).all(|i| patch.min[i] <= xz[i] && xz[i] < patch.max[i])
            {
                let mean_height =
                    0.5 * (f64::from(patch.blade_height[0]) + f64::from(patch.blade_height[1]));
                let face =
                    0.5 * f64::from(patch.density) * mean_height * f64::from(patch.blade_width);
                *area = (f64::from(*area) + face).min(f64::from(f32::MAX)) as f32;
            }
            // An authored density of 12 blades/mВІ gives half coverage.
            let weight = clip.population / (12.0 + f64::from(patch.density));
            density_area += weight;
            for (channel, tint) in color.iter_mut().zip(patch.color) {
                *channel += weight * f64::from(tint);
            }
        }
    });
    if density_area == 0.0 {
        return [base[0], base[1], base[2], 0.0];
    }

    let footprint = (f64::from(bounds[1][0]) - f64::from(bounds[0][0]))
        * (f64::from(bounds[1][1]) - f64::from(bounds[0][1]));
    let weight = style.strength * (density_area / footprint).min(1.0) as f32;
    let [r, g, b] = color.map(|channel| (channel / density_area).clamp(0.0, 1.0) as f32);
    let tint = Color::srgb(r, g, b).to_linear().to_f32_array();
    let mut result = base;
    for channel in 0..3 {
        result[channel] = VectorSpace::lerp(base[channel], tint[channel], weight);
    }
    // The opt-in terrain material consumes alpha as coverage and keeps
    // rendered terrain opaque. Legacy surface colors retain their alpha.
    result[3] = weight;
    result
}

pub(super) struct Built {
    pub compact: Option<compact::Page>,
    pub mesh: Mesh,
    pub grass: Vec<(Mesh, StandardMaterial)>,
    pub counts: GrassCounts,
    pub bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::mesh::VertexAttributeValues;
    use mundus_world::{TerrainSample, TerrainVertex};

    fn colors(mesh: &Mesh) -> &[[f32; 4]] {
        let Some(VertexAttributeValues::Float32x4(values)) = mesh.attribute(Mesh::ATTRIBUTE_COLOR)
        else {
            panic!("expected linear RGBA vertex colors");
        };
        values
    }

    fn color_at(mesh: &Mesh, position: [f32; 3]) -> [f32; 4] {
        let Some(VertexAttributeValues::Float32x3(positions)) =
            mesh.attribute(Mesh::ATTRIBUTE_POSITION)
        else {
            panic!("expected terrain positions");
        };
        let at = positions.iter().position(|p| *p == position).unwrap();
        colors(mesh)[at]
    }

    #[test]
    fn terrain_palette_changes_exact_material_ids_without_changing_mesh_size() {
        let page = TerrainPage {
            vertices: [2, 5, 7]
                .into_iter()
                .zip([[0., 0., 0.], [0., 0., 1.], [1., 0., 0.]])
                .map(|(material, position)| TerrainVertex {
                    position,
                    normal: [0., 1., 0.],
                    material,
                })
                .collect(),
            indices: vec![0, 1, 2],
        };
        let meadow = Color::srgb(0.31, 0.43, 0.22).to_linear().to_f32_array();
        let rock = Color::srgb(0.41, 0.42, 0.40).to_linear().to_f32_array();
        let appearance = TerrainAppearance {
            colors: [(2, meadow), (7, rock)].into(),
            ..default()
        };
        let patches = GrassPatchIndex::new(Vec::new());
        let (legacy, legacy_bytes, _) = surface_mesh(page.clone(), None, &patches, None, None);
        let (scenic, scenic_bytes, _) = surface_mesh(page, Some(&appearance), &patches, None, None);
        assert_eq!(legacy_bytes, scenic_bytes);
        let legacy = colors(&legacy);
        assert_eq!(colors(&scenic), &[meadow, legacy[1], rock]);
        let fallback = Color::hsl((5.0 * 137.508 + 107.0) % 360.0, 0.42, 0.43)
            .to_linear()
            .to_f32_array();
        assert_eq!(legacy[1], fallback);
    }

    #[test]
    fn grass_surface_moments_keep_authored_products_and_reject_ambiguous_triangles() {
        let page = TerrainPage {
            vertices: [[1., 0., 1.], [7., 0., 1.], [1., 0., 7.]]
                .map(|position| TerrainVertex {
                    position,
                    normal: [0., 1., 0.],
                    material: 1,
                })
                .into(),
            indices: vec![0, 1, 2],
        };
        let patch = GrassPatch {
            id: "tall".into(),
            min: [0.; 2],
            max: [8.; 2],
            density: 2.,
            seed: 1,
            blade_height: [1., 3.],
            blade_width: 0.25,
            color: [0.3, 0.5, 0.2],
            terrain_materials: vec![1],
        };
        let short = GrassPatch {
            id: "short".into(),
            density: 8.,
            blade_height: [0.25; 2],
            blade_width: 0.5,
            ..patch.clone()
        };
        let appearance = TerrainAppearance {
            grass: Some(TerrainGrass::default()),
            ..default()
        };
        let build = |page: TerrainPage, patches: Vec<GrassPatch>, enabled: bool| {
            let owner = enabled.then(|| coverage::CardArea::new(&page, None));
            let (mesh, bytes, _) = surface_mesh(
                page,
                Some(&appearance),
                &GrassPatchIndex::new(patches),
                None,
                owner,
            );
            let values = mesh.attribute(Mesh::ATTRIBUTE_UV_0).map(|a| {
                let VertexAttributeValues::Float32x2(uv) = a else {
                    panic!("grass area UV layout")
                };
                uv.clone()
            });
            (bytes, values)
        };
        let (base, none) = build(page.clone(), vec![patch.clone()], false);
        assert!(none.is_none());
        let (bytes, area) = build(page.clone(), vec![patch.clone(), short], true);
        assert_eq!(bytes - base, 3 * 8);
        assert_eq!(area.unwrap(), vec![[1., 0.]; 3]);
        let cut = GrassPatch {
            id: "inside".into(),
            min: [2.; 2],
            max: [3.; 2],
            ..patch.clone()
        };
        assert_eq!(
            build(page.clone(), vec![patch.clone(), cut], true)
                .1
                .unwrap(),
            vec![[0.; 2]; 3]
        );
        let mut mixed = page.clone();
        mixed.vertices[1].material = 7;
        assert_eq!(
            build(mixed, vec![patch.clone()], true).1.unwrap(),
            vec![[0.; 2]; 3]
        );
        assert_eq!(build(page, Vec::new(), true).1.unwrap(), vec![[0.; 2]; 3]);
    }

    #[test]
    fn authored_turf_colors_agree_on_page_seams_and_overview_samples() {
        let terrain = Terrain {
            origin: [-128.0, -64.0],
            spacing: 8.0,
            dimensions: [33, 33],
            samples: (0..33 * 33)
                .map(|sample| TerrainSample {
                    height: 0.0,
                    material: if sample % 33 > 18 { 2 } else { 1 },
                })
                .collect(),
        };
        let layout = TerrainLayout::from(&terrain);
        let base = [0.08, 0.12, 0.07, 1.0];
        let mut appearance = TerrainAppearance {
            colors: [(1, base), (2, base)].into(),
            grass: Some(TerrainGrass::default()),
        };
        let patch = GrassPatch {
            id: "valley".into(),
            min: [-80.0, -60.0],
            max: [64.0, 56.0],
            density: 24.0,
            seed: 0,
            blade_height: [0.22, 0.6],
            blade_width: 0.035,
            color: [0.24, 0.53, 0.14],
            terrain_materials: vec![1],
        };
        // Exercise the indexed path with distant irrelevant patches.
        let patches = GrassPatchIndex::new(
            std::iter::once(patch.clone())
                .chain((0..12).map(|i| GrassPatch {
                    id: format!("distant-{i}"),
                    min: [1000.0 + 128.0 * i as f32, 1000.0],
                    max: [1100.0 + 128.0 * i as f32, 1100.0],
                    ..patch.clone()
                }))
                .collect(),
        );
        let fine = layout
            .build_page(&terrain, [0, 0], TerrainLod::Fine)
            .unwrap();
        let coarse = layout
            .build_page(&terrain, [1, 0], TerrainLod::Coarse)
            .unwrap();
        let overview = layout
            .build_tile(&terrain, layout.overview_root().unwrap(), 0)
            .unwrap();
        let (near_mesh, before_tint, _) =
            surface_mesh(fine.clone(), Some(&appearance), &patches, None, None);
        let (next_page, _, _) = surface_mesh(coarse, Some(&appearance), &patches, None, None);
        let (far_mesh, _, _) = surface_mesh(overview, Some(&appearance), &patches, None, None);
        let seam = color_at(&near_mesh, [0.0, 0.0, 0.0]);
        assert!(seam[1] > base[1]);
        assert!((seam[3] - 0.8 * 24.0 / 36.0).abs() < 1e-6);
        assert_eq!(seam, color_at(&next_page, [0.0, 0.0, 0.0]));
        assert_eq!(seam, color_at(&far_mesh, [0.0, 0.0, 0.0]));
        let interior = color_at(&near_mesh, [-64.0, 0.0, 0.0]);
        assert_eq!(seam, interior);
        assert_eq!(interior, color_at(&far_mesh, [-64.0, 0.0, 0.0]));
        let patch_edge = color_at(&near_mesh, [-80.0, 0.0, 0.0]);
        assert!(
            patch_edge
                .into_iter()
                .all(|value| (0.0..=1.0).contains(&value))
        );
        assert!(base[1] < patch_edge[1] && patch_edge[1] < interior[1]);
        assert!((patch_edge[3] * 2.0 - seam[3]).abs() < 1e-6);
        let no_grass = [base[0], base[1], base[2], 0.0];
        assert_eq!(color_at(&near_mesh, [-128.0, 0.0, 0.0]), no_grass);
        assert_eq!(color_at(&far_mesh, [32.0, 0.0, 0.0]), no_grass);

        appearance.grass = None;
        let (plain, plain_bytes, _) = surface_mesh(fine, Some(&appearance), &patches, None, None);
        assert_eq!(before_tint, plain_bytes);
        assert_eq!(near_mesh.indices(), plain.indices());
        assert_eq!(
            near_mesh.attribute(Mesh::ATTRIBUTE_POSITION),
            plain.attribute(Mesh::ATTRIBUTE_POSITION)
        );
        assert_eq!(color_at(&plain, [0.0, 0.0, 0.0]), base);
    }

    #[test]
    fn clumps_follow_rendered_triangles_and_stay_in_reserved_tile_ownership() {
        let terrain = Terrain {
            origin: [0.0; 2],
            spacing: 4.0,
            dimensions: [257, 257],
            samples: (0..257 * 257)
                .map(|i| TerrainSample {
                    height: (i % 257) as f32 * 0.5 - (i / 257) as f32 * 0.25,
                    material: if i % 257 < 24 { 1 } else { 2 },
                })
                .collect(),
        };
        let layout = TerrainLayout::from(&terrain);
        let bounds = Bounds {
            min: [0.0, -64.0, 0.0],
            max: [1024.0, 128.0, 1024.0],
        };
        let patch = GrassPatch {
            id: "meadow".into(),
            min: [0.0; 2],
            max: [256.0; 2],
            density: 100.0,
            seed: 0,
            blade_height: [0.2, 0.6],
            blade_width: 0.035,
            color: [0.24, 0.53, 0.14],
            terrain_materials: vec![1],
        };
        let legacy = PageSource::new(layout, PageData::Cooked, vec![patch.clone()], bounds);
        let mut source = PageSource::new(layout, PageData::Cooked, vec![patch], bounds);
        source.enable_grass_geometry(None);
        let appearance = TerrainAppearance {
            grass: Some(TerrainGrass {
                strength: 1.0,
                ..default()
            }),
            ..default()
        };
        let page = |coord, lod| layout.build_page(&terrain, coord, lod).unwrap();
        let first = TerrainTile {
            level: 0,
            coord: [0, 0],
        };
        let next = TerrainTile {
            level: 0,
            coord: [1, 0],
        };
        let overview = TerrainTile {
            level: 1,
            coord: [0, 0],
        };
        let far = layout.overview_root().unwrap();
        assert_eq!(
            source.coarse_cost([0, 0]).gpu - legacy.coarse_cost([0, 0]).gpu,
            clumps::RESERVATION
        );
        assert_eq!(
            source.fine_cost([0, 0], 0).gpu,
            legacy.fine_cost([0, 0], 0).gpu
        );
        assert!(source.page_clump_grid(first, TerrainLod::Fine).is_none());
        assert_eq!(
            source.overview_cost(overview).unwrap().gpu
                - legacy.overview_cost(overview).unwrap().gpu,
            clumps::RESERVATION
        );
        assert!(source.overview_cost(far) == legacy.overview_cost(far));

        let roots_for =
            |page: TerrainPage, tile: TerrainTile, [min_x, max_x]: [f32; 2]| {
                let vertices = page.vertices.len();
                let indices = page.indices.clone();
                let (_, before, empty) =
                    surface_mesh(page.clone(), Some(&appearance), &source.patches, None, None);
                assert_eq!(empty, 0);
                let (mesh, after, count) = surface_mesh(
                    page,
                    Some(&appearance),
                    &source.patches,
                    source.clump_grid(tile),
                    None,
                );
                assert!((1..=clumps::MAX_PER_TILE).contains(&count));
                assert_eq!(after - before, count as u64 * clumps::BYTES_PER_CLUMP);
                let budget = source.overview_cost(tile).unwrap().gpu;
                assert!(after <= budget);
                let Some(Indices::U32(mesh_indices)) = mesh.indices() else {
                    panic!("expected indexed terrain");
                };
                assert_eq!(&mesh_indices[..indices.len()], &indices);
                assert_eq!(
                    mesh_indices.len(),
                    indices.len() + count * clumps::INDICES.len()
                );
                let Some(VertexAttributeValues::Float32x3(positions)) =
                    mesh.attribute(Mesh::ATTRIBUTE_POSITION)
                else {
                    panic!("expected positions");
                };
                let Some(VertexAttributeValues::Float32x3(normals)) =
                    mesh.attribute(Mesh::ATTRIBUTE_NORMAL)
                else {
                    panic!("expected normals");
                };
                assert!(normals[vertices..].iter().all(|normal| {
                    let normal = Vec3::from_array(*normal);
                    normal.y > 0.0 && normal.is_normalized()
                }));
                positions[vertices..]
                    .as_chunks::<{ clumps::VERTICES_PER_CLUMP }>()
                    .0
                    .iter()
                    .map(|clump| {
                        assert!(clump.iter().all(|p| p.iter().all(|c| c.is_finite())
                            && min_x <= p[0]
                            && p[0] < max_x));
                        let [a, b] = [clump[0], clump[2]].map(Vec3::from_array);
                        let root = (a + b) * 0.5;
                        let rendered_height = root.x / 8.0 - root.z / 16.0;
                        assert!((rendered_height - root.y).abs() <= 0.5);
                        assert!(root.x < 96.0, "unsupported material acquired clumps");
                        root.xz()
                    })
                    .collect::<Vec<_>>()
            };
        let coarse = roots_for(page([0, 0], TerrainLod::Coarse), first, [0.0, 64.0]);
        let neighbor = roots_for(page([1, 0], TerrainLod::Coarse), next, [64.0, 128.0]);
        let stitched = roots_for(
            layout
                .build_tile(&terrain, overview, TerrainTile::X_MAX)
                .unwrap(),
            overview,
            [0.0, 128.0],
        );
        let contains = |roots: &[Vec2], point: Vec2| roots.iter().any(|p| p.distance(point) < 1e-4);
        assert!(neighbor.iter().all(|point| !contains(&coarse, *point)));
        assert!(stitched.iter().any(|point| point.x > 64.0));
        assert!(
            stitched
                .iter()
                .filter(|point| point.x < 64.0 && point.y < 64.0)
                .all(|point| contains(&coarse, *point))
        );
        let previous = source.fine_cost([0, 0], 17);
        let mut request = Request {
            digest: None,
            space: "meadow".into(),
            root: Entity::PLACEHOLDER,
            revision: 0,
            generation: 0,
            edit_epoch: 0,
            coord: [0, 0],
            lod: TerrainLod::Fine,
            view: "main",
            cost: previous,
        };
        let plain = source
            .build_meshes(
                page([0, 0], TerrainLod::Fine),
                &request,
                Some(&appearance),
                17,
            )
            .unwrap();
        source.enable_blade_fade([52.0, 112.0], 112.0);
        assert_eq!(source.blade_fade(), Some([52.0, 112.0]));
        request.cost = source.fine_cost([0, 0], 17);
        assert_eq!(
            request.cost.gpu - previous.gpu,
            clumps::RESERVATION + 17 * 24
        );
        assert!(source.page_clump_grid(first, TerrainLod::Fine).is_some());
        let faded = source
            .build_meshes(
                page([0, 0], TerrainLod::Fine),
                &request,
                Some(&appearance),
                17,
            )
            .unwrap();
        assert_eq!(faded.counts.blades, plain.counts.blades);
        assert!(faded.mesh.count_vertices() > plain.mesh.count_vertices());
        let added_clump_vertices = faded.mesh.count_vertices() - plain.mesh.count_vertices();
        assert_eq!(
            faded.bytes - plain.bytes,
            (added_clump_vertices / clumps::VERTICES_PER_CLUMP) as u64 * clumps::BYTES_PER_CLUMP
                + faded.counts.blades as u64 * 24
        );
        source.enable_blade_fade([52.0, 112.0], 56.0);
        assert_eq!(source.blade_fade(), Some([26.0, 56.0]));
    }
}
