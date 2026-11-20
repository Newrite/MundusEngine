use super::{Request, TerrainAppearance};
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
    TerrainLod, TerrainPage,
};
use std::sync::Arc;

// Three vertices, each with an f32 position and normal.
const GRASS_BLADE_BYTES: u64 = 3 * (12 + 12);

pub(super) struct OverviewMesh {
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
            bounds,
            full_coarse_gpu: 0,
            coarse: default(),
            coarse_read: 0,
            coarse_gpu: 0,
        };
        // The four possible shapes include thin partial pages, which can
        // cost more than a full page because of their different triangulation.
        let [nx, nz] = layout.page_counts();
        source.coarse = [0, nx - 1]
            .map(|x| [0, nz - 1].map(|z| source.surface_cost([x, z], TerrainLod::Coarse)));
        for (x, cols) in [nx - 1, 1].into_iter().enumerate() {
            for (z, rows) in [nz - 1, 1].into_iter().enumerate() {
                let cost = source.coarse[x][z];
                source.coarse_read = source.coarse_read.max(cost.read);
                source.coarse_gpu = source.coarse_gpu.max(cost.gpu);
                source.full_coarse_gpu +=
                    u128::from(cols) * u128::from(rows) * u128::from(cost.gpu);
            }
        }
        source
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
            gpu: vertices * 40 + triangles * 12,
        }
    }
    pub(super) fn fine_cost(&self, coord: [u32; 2], grass_limit: usize) -> Cost {
        let mut cost = self.surface_cost(coord, TerrainLod::Fine);
        let grass = environment::grass_candidates(
            &self.patches,
            self.layout.page_bounds(coord).expect("valid page"),
            grass_limit,
        );
        cost.gpu += grass as u64 * GRASS_BLADE_BYTES;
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
                |xz| self.layout.fine_surface_at(r.coord, &page, xz),
                |mesh, material| grass.push((mesh, material)),
            )
        } else {
            GrassCounts::default()
        };
        let (mesh, surface_bytes) = surface_mesh(page, appearance, &self.patches);
        let bytes = surface_bytes + counts.blades as u64 * GRASS_BLADE_BYTES;
        if bytes > r.cost.gpu {
            return Err("terrain page exceeded its GPU reservation".into());
        }
        Ok(Built {
            mesh,
            grass,
            counts,
            bytes,
        })
    }

    pub(super) fn overview_cost(&self, tile: mundus_world::TerrainTile) -> Option<Cost> {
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
        let gpu = logical / 18 * (40 + 2 * 12);
        Some(Cost { logical, read, gpu })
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
            let (mesh, bytes) = surface_mesh(page, appearance, &self.patches);
            if bytes > cost.gpu {
                return Err("overview exceeded its GPU reservation".into());
            }
            let bounds = mesh
                .get_aabb()
                .filter(|a| a.center.is_finite() && a.half_extents.is_finite())
                .ok_or_else(|| format!("unrepresentable terrain overview bounds {tile:?}"))?;
            Ok(OverviewMesh {
                mesh,
                bytes,
                bounds,
            })
        })();
        (result, read_bytes)
    }
}

fn surface_mesh(
    page: TerrainPage,
    appearance: Option<&TerrainAppearance>,
    patches: &GrassPatchIndex,
) -> (Mesh, u64) {
    let mut positions = Vec::with_capacity(page.vertices.len());
    let mut normals = Vec::with_capacity(page.vertices.len());
    let mut colors = Vec::with_capacity(page.vertices.len());
    let grass = appearance.and_then(|appearance| appearance.grass);
    for v in page.vertices {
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
            )
        }));
    }
    let bytes = positions.len() as u64 * 40 + page.indices.len() as u64 * 4;
    let mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
    .with_inserted_attribute(Mesh::ATTRIBUTE_COLOR, colors)
    .with_inserted_indices(Indices::U32(page.indices));
    (mesh, bytes)
}

fn turf_color(
    patches: &GrassPatchIndex,
    style: TerrainGrass,
    xz: [f32; 2],
    material: u16,
    base: [f32; 4],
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
            // An authored density of 12 blades/m² gives half coverage.
            let weight = clip.population / (12.0 + f64::from(patch.density));
            density_area += weight;
            for (channel, tint) in color.iter_mut().zip(patch.color) {
                *channel += weight * f64::from(tint);
            }
        }
    });
    if density_area == 0.0 {
        return base;
    }

    let footprint = (f64::from(bounds[1][0]) - f64::from(bounds[0][0]))
        * (f64::from(bounds[1][1]) - f64::from(bounds[0][1]));
    let weight = style.strength * (density_area / footprint).min(1.0) as f32;
    let [r, g, b] = color.map(|channel| (channel / density_area).clamp(0.0, 1.0) as f32);
    let fine = turf_noise(xz, f64::from(style.patch_size_meters), 0);
    let broad = turf_noise(xz, 3.5 * f64::from(style.patch_size_meters), 1);
    let brightness = 0.63 + 0.64 * (0.38 * fine + 0.62 * broad);
    let tint = Color::srgb(r, g, b).to_linear().to_f32_array();
    let mut result = base;
    for channel in 0..3 {
        let tint = (brightness * tint[channel]).min(1.0);
        result[channel] = VectorSpace::lerp(base[channel], tint, weight);
    }
    result
}

fn turf_noise(xz: [f32; 2], cell_size: f64, seed: u32) -> f32 {
    let [x, z] = xz.map(|axis| f64::from(axis) / cell_size);
    let [cell_x, cell_z] = [x.floor(), z.floor()];
    let smooth = |value| value * value * (3.0 - 2.0 * value);
    let u = smooth((x - cell_x) as f32);
    let v = smooth((z - cell_z) as f32);
    let sample = |dx, dz| {
        // Hash the world lattice corners. Adjacent cells share edge values.
        let x = (cell_x as i64 as u32).wrapping_add(dx);
        let z = (cell_z as i64 as u32).wrapping_add(dz);
        let mut hash = x.wrapping_mul(0x9E37_79B1) ^ z.wrapping_mul(0x85EB_CA77) ^ seed;
        hash = (hash ^ (hash >> 16)).wrapping_mul(0x7FEB_352D);
        hash = (hash ^ (hash >> 15)).wrapping_mul(0x846C_A68B);
        ((hash ^ (hash >> 16)) >> 8) as f32 / 16_777_215.0
    };
    let row = |z| VectorSpace::lerp(sample(0, z), sample(1, z), u);
    VectorSpace::lerp(row(0), row(1), v)
}

pub(super) struct Built {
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
        let (legacy, legacy_bytes) = surface_mesh(page.clone(), None, &patches);
        let (scenic, scenic_bytes) = surface_mesh(page, Some(&appearance), &patches);
        assert_eq!(legacy_bytes, scenic_bytes);
        let legacy = colors(&legacy);
        assert_eq!(colors(&scenic), &[meadow, legacy[1], rock]);
        let fallback = Color::hsl((5.0 * 137.508 + 107.0) % 360.0, 0.42, 0.43)
            .to_linear()
            .to_f32_array();
        assert_eq!(legacy[1], fallback);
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
        let (near_mesh, before_tint) = surface_mesh(fine.clone(), Some(&appearance), &patches);
        let (next_page, _) = surface_mesh(coarse, Some(&appearance), &patches);
        let (far_mesh, _) = surface_mesh(overview, Some(&appearance), &patches);
        let seam = color_at(&near_mesh, [0.0, 0.0, 0.0]);
        assert!(seam[1] > base[1] && seam[3] == base[3]);
        assert_eq!(seam, color_at(&next_page, [0.0, 0.0, 0.0]));
        assert_eq!(seam, color_at(&far_mesh, [0.0, 0.0, 0.0]));
        let interior = color_at(&near_mesh, [-64.0, 0.0, 0.0]);
        assert!((seam[1] - interior[1]).abs() > 0.01);
        assert_eq!(interior, color_at(&far_mesh, [-64.0, 0.0, 0.0]));
        let patch_edge = color_at(&near_mesh, [-80.0, 0.0, 0.0]);
        assert!(
            patch_edge
                .into_iter()
                .all(|value| (0.0..=1.0).contains(&value))
        );
        assert!(base[1] < patch_edge[1] && patch_edge[1] < interior[1]);
        assert_eq!(color_at(&near_mesh, [-128.0, 0.0, 0.0]), base);
        assert_eq!(color_at(&far_mesh, [32.0, 0.0, 0.0]), base);

        appearance.grass = None;
        let (plain, plain_bytes) = surface_mesh(fine, Some(&appearance), &patches);
        assert_eq!(before_tint, plain_bytes);
        assert_eq!(near_mesh.indices(), plain.indices());
        assert_eq!(
            near_mesh.attribute(Mesh::ATTRIBUTE_POSITION),
            plain.attribute(Mesh::ATTRIBUTE_POSITION)
        );
        assert_eq!(color_at(&plain, [0.0, 0.0, 0.0]), base);
    }
}
