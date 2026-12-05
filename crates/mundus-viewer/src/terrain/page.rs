use super::{
    Request, TerrainAppearance,
    ray::{RasterSamples, TerrainRaySources},
};
use crate::{grass, residency};
use bevy::prelude::*;
use bevy_wilderness::streamed::{Page as SurfacePage, Sample};
use mundus_vfs::Vfs;
use mundus_world::{
    Bounds, GrassPatch, GrassPatchIndex, Terrain, TerrainGeometrySnapshot, TerrainLayout,
    TerrainLod, TerrainPage, TerrainTile,
};
use std::sync::Arc;

pub(super) struct OverviewMesh {
    pub ray: Option<RasterSamples>,
    pub surface: SurfacePage,
    pub bytes: u64,
}
pub(super) type OverviewRead = (Result<OverviewMesh, String>, Option<u64>);

pub(crate) enum PageData {
    Cooked,
    InstalledEditor,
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
    record_appearance: Option<Arc<TerrainAppearance>>,
    inspect_samples: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Cost {
    pub logical: u64,
    pub read: u64,
    pub gpu: u64,
}

impl Cost {
    /// One three-row RGBA32Uint image per patch. The canonical terrain record
    /// uses 18 bytes per vertex, regardless of triangulation or stitch mask.
    pub(super) fn sample_bytes(self) -> u64 {
        self.logical / 18 * 48
    }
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
            record_appearance: None,
            inspect_samples: false,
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

    pub(crate) fn with_record_appearance(mut self, appearance: Arc<TerrainAppearance>) -> Self {
        self.record_appearance = Some(appearance);
        self
    }

    pub(crate) fn record_appearance(&self) -> Option<&Arc<TerrainAppearance>> {
        self.record_appearance.as_ref()
    }

    pub(crate) fn with_sample_inspection(mut self, enabled: bool) -> Self {
        self.inspect_samples = enabled;
        self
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

    fn has_cached_pages(&self) -> bool {
        matches!(self.data, PageData::Cooked | PageData::InstalledEditor)
    }
    pub(super) fn is_editor(&self) -> bool {
        matches!(self.data, PageData::Editor | PageData::InstalledEditor)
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
        let read = if !self.has_cached_pages() {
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
            gpu: vertices * SurfacePage::VERTEX_BYTES + triangles * 12,
        }
    }
    pub(super) fn fine_cost(&self, coord: [u32; 2]) -> Cost {
        let mut cost = self.surface_cost(coord, TerrainLod::Fine);
        cost.gpu += grass::page_reservation(&self.patches, &self.layout, coord);
        cost
    }
    pub(super) fn build(
        &self,
        vfs: Arc<Vfs>,
        r: &Request,
        snapshot: Option<Result<Arc<TerrainGeometrySnapshot>, String>>,
        appearance: Option<&TerrainAppearance>,
        ray_sources: Option<&TerrainRaySources>,
    ) -> (Result<Built, String>, u64) {
        let page = match (&self.data, snapshot) {
            (PageData::InstalledEditor, Some(snapshot)) => (
                snapshot.and_then(|p| p.build(0).map_err(|e| e.to_string())),
                0,
            ),
            (PageData::Editor, snapshot) => (
                snapshot
                    .expect("editor page admitted with live snapshot")
                    .and_then(|p| p.build(0).map_err(|e| e.to_string())),
                0,
            ),
            (PageData::Authoring(terrain), _) => (
                self.layout
                    .build_page(terrain, r.coord, r.lod)
                    .map_err(|e| e.to_string()),
                0,
            ),
            (PageData::Cooked | PageData::InstalledEditor, _) => {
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
                .and_then(|page| self.build_meshes(page, r, appearance, ray_sources)),
            page.1,
        )
    }
    fn build_meshes(
        &self,
        page: TerrainPage,
        r: &Request,
        appearance: Option<&TerrainAppearance>,
        ray_sources: Option<&TerrainRaySources>,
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
        let grass = (r.lod == TerrainLod::Fine)
            .then(|| grass::build_page(&self.patches, &self.layout, r.coord, &page))
            .flatten();
        let surface = self.surface_page(page, appearance)?;
        let bytes = surface.bytes() + grass.as_ref().map_or(0, |g| g.stats().map_bytes);
        if bytes > r.cost.gpu {
            return Err("terrain page exceeded its GPU reservation".into());
        }
        Ok(Built {
            ray: ray_sources.map(|s| s.retain(&surface)),
            surface,
            grass,
            bytes,
        })
    }

    fn surface_page(
        &self,
        page: TerrainPage,
        appearance: Option<&TerrainAppearance>,
    ) -> Result<SurfacePage, String> {
        let appearance = self.record_appearance.as_deref().or(appearance);
        let samples = page
            .vertices
            .into_iter()
            .map(|v| {
                let color = appearance.and_then(|a| a.colors.get(&v.material)).copied();
                let albedo = match color {
                    Some(color) => color,
                    None if self.record_appearance.is_some() => {
                        return Err(format!(
                            "prepared TerrainLayer palette is missing slot {}",
                            v.material
                        ));
                    }
                    None => {
                        let hue = (f32::from(v.material) * 137.508 + 107.) % 360.;
                        Color::hsl(hue, 0.42, 0.43).to_linear().to_f32_array()
                    }
                };
                Ok(Sample {
                    position: v.position,
                    normal: v.normal,
                    albedo: [albedo[0], albedo[1], albedo[2]],
                    far_cover: grass::far_cover(
                        &self.patches,
                        [v.position[0], v.position[2]],
                        v.material,
                    ),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut surface = SurfacePage::new(samples, page.indices).map_err(str::to_string)?;
        if self.inspect_samples {
            surface.retain_sample_image();
        }
        Ok(surface)
    }

    pub(super) fn overview_cost(&self, tile: TerrainTile) -> Option<Cost> {
        if tile.level == 0 {
            return Some(self.coarse_cost(tile.coord));
        }
        let logical = self.layout.tile_byte_len(tile)?;
        let read = if self.has_cached_pages() {
            Vfs::range_read_bound(0..logical, logical)?
        } else {
            0
        };
        // A triangulated disk has fewer than two triangles per vertex.
        let gpu = logical / 18 * (SurfacePage::VERTEX_BYTES + 2 * 12);
        Some(Cost { logical, read, gpu })
    }

    pub(super) fn build_overview(
        &self,
        vfs: &Vfs,
        space: &str,
        reservation: (super::cover::CoverTile, Cost),
        snapshot: Option<Result<Arc<TerrainGeometrySnapshot>, String>>,
        appearance: Option<&TerrainAppearance>,
        ray_sources: Option<&TerrainRaySources>,
    ) -> OverviewRead {
        let (key, cost) = reservation;
        let tile = key.tile;
        let mut read_bytes = Some(0);
        let result = (|| {
            let page = match (&self.data, snapshot) {
                (PageData::InstalledEditor, Some(snapshot)) => snapshot?
                    .build(key.stitch_mask)
                    .map_err(|e| e.to_string())?,
                (PageData::Cooked | PageData::InstalledEditor, _) => {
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
                (PageData::Authoring(t), _) => if tile.level == 0 {
                    self.layout.build_page(t, tile.coord, TerrainLod::Coarse)
                } else {
                    self.layout.build_tile(t, tile, key.stitch_mask)
                }
                .map_err(|e| e.to_string())?,
                (PageData::Editor, snapshot) => snapshot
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
            let surface = self.surface_page(page, appearance)?;
            let bytes = surface.bytes();
            if bytes > cost.gpu {
                return Err("overview exceeded its GPU reservation".into());
            }
            Ok(OverviewMesh {
                ray: ray_sources.map(|s| s.retain(&surface)),
                surface,
                bytes,
            })
        })();
        (result, read_bytes)
    }
}

pub(super) struct Built {
    pub ray: Option<RasterSamples>,
    pub surface: SurfacePage,
    pub grass: Option<grass::Page>,
    pub bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terrain::{PageAssets, cover::CoverTile};
    use mundus_world::TerrainSample;

    #[test]
    fn prepared_palette_reaches_the_attached_wilderness_sample_image() {
        let terrain = Terrain {
            origin: [0., 0.],
            spacing: 1.,
            dimensions: [2, 2],
            samples: vec![
                TerrainSample {
                    height: 2.,
                    material: 7
                };
                4
            ],
        };
        let layout = TerrainLayout::from(&terrain);
        let bounds = Bounds {
            min: [-3.; 3],
            max: [3.; 3],
        };
        let source = PageSource::new(layout, PageData::Cooked, vec![], bounds)
            .with_record_appearance(Arc::new(TerrainAppearance {
                colors: [(7, [0.2, 0.5, 0.75, 1.0])].into_iter().collect(),
            }))
            .with_sample_inspection(true);
        let base = layout
            .build_page(&terrain, [0, 0], TerrainLod::Fine)
            .unwrap();
        let page = source.surface_page(base.clone(), None).unwrap();
        let mut meshes = Assets::default();
        let mut images = Assets::default();
        let mut materials = Assets::default();
        let (_, image, material) = page.upload(
            &mut bevy_wilderness::streamed::PatchMeshes::default(),
            &mut meshes,
            &mut images,
            &mut materials,
        );
        let bound = &materials.get(material.id()).unwrap().extension;
        assert_eq!(bound.samples, image);
        for (index, vertex) in base.vertices.iter().enumerate() {
            let sample = bound.vertex_sample(&images, index).unwrap();
            assert_eq!(sample.position, vertex.position);
            assert_eq!(sample.normal, vertex.normal);
            assert_eq!(sample.albedo, [0.2, 0.5, 0.75]);
        }
        assert!(bound.vertex_sample(&images, base.vertices.len()).is_none());
    }

    #[test]
    fn cooked_vfs_stitched_overview_uploads_exact_indices_and_displaced_bounds() {
        let terrain = Terrain {
            origin: [100., -50.],
            spacing: 2.,
            dimensions: [65, 65],
            samples: (0..65 * 65)
                .map(|i| TerrainSample {
                    height: (i % 65) as f32 - (i / 65) as f32,
                    material: 7,
                })
                .collect(),
        };
        let layout = TerrainLayout::from(&terrain);
        let tile = TerrainTile {
            level: 1,
            coord: [1, 0],
        };
        let mask = TerrainTile::X_MIN;
        let page = layout.build_tile(&terrain, tile, mask).unwrap();
        let key = TerrainLayout::tile_key("world", tile);
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, page.encode()).unwrap();
        let vfs = Vfs::new(vec![mundus_vfs::Mount::loose(root.path()).unwrap()]);
        let source = PageSource::new(
            layout,
            PageData::Cooked,
            vec![],
            Bounds {
                min: [-100.; 3],
                max: [500.; 3],
            },
        );
        let cost = source.overview_cost(tile).unwrap();
        let ray_sources = TerrainRaySources::new(1 << 20);
        let (built, read) = source.build_overview(
            &vfs,
            "world",
            (
                CoverTile {
                    tile,
                    stitch_mask: mask,
                },
                cost,
            ),
            None,
            None,
            Some(&ray_sources),
        );
        let built = built.unwrap();
        assert_eq!(
            ray_sources.resident_bytes(),
            (page.vertices.len() as u64 * 32, 0)
        );
        assert_eq!(read, Some(cost.logical));
        assert!(built.bytes <= cost.gpu);
        let (mut meshes, mut cache, mut images, mut materials) = Default::default();
        let buffer = PageAssets {
            meshes: &mut meshes,
            cache: &mut cache,
            images: &mut images,
            materials: &mut materials,
        }
        .surface(built.surface, built.ray, None);
        let mesh = meshes.get(&buffer.geometry.handle).unwrap();
        assert_eq!(
            mesh.indices(),
            Some(&bevy::mesh::Indices::U32(page.indices))
        );
        assert!(
            mesh.attribute(Mesh::ATTRIBUTE_POSITION)
                .unwrap()
                .as_float3()
                .unwrap()
                .iter()
                .all(|p| p[1] == 0.)
        );
        let expected_min = page
            .vertices
            .iter()
            .map(|v| v.position[1])
            .reduce(f32::min)
            .unwrap();
        let expected_max = page
            .vertices
            .iter()
            .map(|v| v.position[1])
            .reduce(f32::max)
            .unwrap();
        assert_eq!(
            (buffer.bounds.min().y, buffer.bounds.max().y),
            (expected_min, expected_max)
        );
    }
}
