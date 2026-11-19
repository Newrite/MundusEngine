use super::Request;
use crate::{
    environment::{self, GrassCounts},
    residency,
};
use bevy::{
    asset::RenderAssetUsages, mesh::Indices, prelude::*, render::render_resource::PrimitiveTopology,
};
use mundus_vfs::Vfs;
use mundus_world::{
    Bounds, GrassPatch, Terrain, TerrainLayout, TerrainLod, TerrainPage, TerrainPageSnapshot,
};
use std::sync::Arc;

pub(crate) enum PageData {
    Cooked,
    Authoring(Terrain),
    Editor,
}

pub(crate) struct PageSource {
    pub layout: TerrainLayout,
    data: PageData,
    patches: Vec<GrassPatch>,
    pub bounds: Bounds,
    pub coarse_gpu: u128,
    pub coarse_read: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Cost {
    pub logical: u64,
    pub read: u64,
    pub gpu: u64,
}

impl PageSource {
    pub(crate) fn new(
        layout: TerrainLayout,
        data: PageData,
        mut patches: Vec<GrassPatch>,
        bounds: Bounds,
    ) -> Self {
        for patch in &mut patches {
            patch.terrain_materials.sort_unstable();
        }
        let mut source = Self {
            layout,
            data,
            patches,
            bounds,
            coarse_gpu: 0,
            coarse_read: 0,
        };
        // All interior pages have the same shape. Validate the room footprint in
        // constant space/time even for a layout that far exceeds this machine.
        let [nx, nz] = layout.page_counts();
        for (x, columns) in [(0, nx - 1), (nx - 1, 1)] {
            for (z, rows) in [(0, nz - 1), (nz - 1, 1)] {
                let cost = source.cost([x, z], TerrainLod::Coarse);
                source.coarse_gpu += u128::from(columns) * u128::from(rows) * u128::from(cost.gpu);
                source.coarse_read = source.coarse_read.max(cost.read);
            }
        }
        source
    }
    pub(super) fn index(&self, coord: [u32; 2]) -> Option<usize> {
        let [w, h] = self.layout.page_counts();
        (coord[0] < w && coord[1] < h)
            .then(|| (u64::from(coord[1]) * u64::from(w) + u64::from(coord[0])) as usize)
    }
    pub(super) fn is_editor(&self) -> bool {
        matches!(self.data, PageData::Editor)
    }
    pub fn page_count(&self) -> u64 {
        let [x, z] = self.layout.page_counts();
        u64::from(x) * u64::from(z)
    }
    pub(super) fn cost(&self, coord: [u32; 2], lod: TerrainLod) -> Cost {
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
        let grass = if lod == TerrainLod::Fine {
            environment::grass_candidates(
                &self.patches,
                self.layout.page_bounds(coord).expect("valid page"),
            ) as u64
        } else {
            0
        };
        Cost {
            logical,
            read,
            gpu: vertices * 40 + triangles * 12 + grass * 72,
        }
    }
    pub(super) fn build(
        &self,
        vfs: Arc<Vfs>,
        r: &Request,
        snapshot: Option<Result<TerrainPageSnapshot, String>>,
    ) -> (Result<Built, String>, u64) {
        let page = match &self.data {
            PageData::Editor => (
                snapshot
                    .expect("editor page admitted with live snapshot")
                    .and_then(|p| p.build(r.lod).map_err(|e| e.to_string())),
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
                match residency::read_range(&vfs, &key, 0..len, len, r.cost.read) {
                    Ok(read) => (
                        self.layout
                            .decode_page(r.coord, r.lod, &read.bytes)
                            .map_err(|e| format!("{key}: {e}")),
                        read.payload_bytes_read,
                    ),
                    Err(e) => return (Err(format!("{key}: {e}")), 0),
                }
            }
        };
        (page.0.and_then(|page| self.build_meshes(page, r)), page.1)
    }
    fn build_meshes(&self, page: TerrainPage, r: &Request) -> Result<Built, String> {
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
                |xz| self.layout.fine_surface_at(r.coord, &page, xz),
                |mesh, material| grass.push((mesh, material)),
            )
        } else {
            GrassCounts::default()
        };
        let mut positions = Vec::with_capacity(page.vertices.len());
        let mut normals = Vec::with_capacity(page.vertices.len());
        let mut colors = Vec::with_capacity(page.vertices.len());
        for v in page.vertices {
            positions.push(v.position);
            normals.push(v.normal);
            let hue = (f32::from(v.material) * 137.508 + 107.) % 360.;
            colors.push(Color::hsl(hue, 0.42, 0.43).to_linear().to_f32_array());
        }
        let bytes =
            positions.len() as u64 * 40 + page.indices.len() as u64 * 4 + counts.blades as u64 * 72;
        if bytes > r.cost.gpu {
            return Err("terrain page exceeded its GPU reservation".into());
        }
        let mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::RENDER_WORLD,
        )
        .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
        .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
        .with_inserted_attribute(Mesh::ATTRIBUTE_COLOR, colors)
        .with_inserted_indices(Indices::U32(page.indices));
        Ok(Built {
            mesh,
            grass,
            counts,
            bytes,
        })
    }
}

pub(super) struct Built {
    pub mesh: Mesh,
    pub grass: Vec<(Mesh, StandardMaterial)>,
    pub counts: GrassCounts,
    pub bytes: u64,
}
