use super::{Request, TerrainColors};
use crate::{
    environment::{self, GrassCounts},
    residency,
};
use bevy::camera::primitives::{Aabb, MeshAabb};
use bevy::{
    asset::RenderAssetUsages, mesh::Indices, prelude::*, render::render_resource::PrimitiveTopology,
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
        colors: Option<&TerrainColors>,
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
                .and_then(|page| self.build_meshes(page, r, colors, grass_limit)),
            page.1,
        )
    }
    fn build_meshes(
        &self,
        page: TerrainPage,
        r: &Request,
        colors: Option<&TerrainColors>,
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
        let (mesh, surface_bytes) = surface_mesh(page, colors);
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
        colors: Option<&TerrainColors>,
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
            let (mesh, bytes) = surface_mesh(page, colors);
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

fn surface_mesh(page: TerrainPage, palette: Option<&TerrainColors>) -> (Mesh, u64) {
    let mut positions = Vec::with_capacity(page.vertices.len());
    let mut normals = Vec::with_capacity(page.vertices.len());
    let mut colors = Vec::with_capacity(page.vertices.len());
    for v in page.vertices {
        positions.push(v.position);
        normals.push(v.normal);
        let override_color = palette
            .and_then(|palette| palette.get(&v.material))
            .copied();
        colors.push(override_color.unwrap_or_else(|| {
            let hue = (f32::from(v.material) * 137.508 + 107.) % 360.;
            Color::hsl(hue, 0.42, 0.43).to_linear().to_f32_array()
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
    use mundus_world::TerrainVertex;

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
        let palette = TerrainColors::from([(2, meadow), (7, rock)]);
        let (legacy, legacy_bytes) = surface_mesh(page.clone(), None);
        let (scenic, scenic_bytes) = surface_mesh(page, Some(&palette));
        let colors = |mesh: &Mesh| {
            let Some(VertexAttributeValues::Float32x4(values)) =
                mesh.attribute(Mesh::ATTRIBUTE_COLOR)
            else {
                panic!("expected linear RGBA vertex colors");
            };
            [values[0], values[1], values[2]]
        };
        assert_eq!(legacy_bytes, scenic_bytes);
        let legacy = colors(&legacy);
        assert_eq!(colors(&scenic), [meadow, legacy[1], rock]);
        let fallback = Color::hsl((5.0 * 137.508 + 107.0) % 360.0, 0.42, 0.43)
            .to_linear()
            .to_f32_array();
        assert_eq!(legacy[1], fallback);
    }
}
