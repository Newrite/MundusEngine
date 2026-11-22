use super::{PREFIX, SunHorizon, project::Face};
use crate::{
    Bounds, GrassPatchIndex, MeshAsset, PlacementPages, Sun, TerrainLayout, TerrainLod,
    TerrainPage, TerrainTile, WaterSurface, WorldError, WorldIndex, invalid, resource_io,
};
use glam::{DVec3, Vec3};
use mundus_vfs::Vfs;
use std::{collections::HashSet, sync::Arc};

#[cfg(test)]
pub(super) mod attribution;

struct Baker<'a> {
    vfs: &'a Vfs,
    layout: TerrainLayout,
    space: &'a str,
    faces: [Face; 2],
    patches: &'a GrassPatchIndex,
    max_reach: f64,
}

impl Baker<'_> {
    fn intersects(&self, rect: [[f64; 2]; 2]) -> bool {
        self.faces.iter().any(|f| f.intersects(rect))
    }
    fn roof(&mut self, lo: [f64; 2], hi: [f64; 2], height: f64) {
        let rect = [lo, hi];
        if !self.intersects(rect) {
            return;
        }
        let corners = [
            [lo[0], lo[1]],
            [hi[0], lo[1]],
            [hi[0], hi[1]],
            [lo[0], hi[1]],
        ]
        .map(|[x, z]| DVec3::new(x, height, z));
        for face in &mut self.faces {
            face.polygon(&corners);
        }
    }
    fn caster(&mut self, b: Bounds) {
        self.roof(
            [b.min[0] as f64, b.min[2] as f64],
            [b.max[0] as f64, b.max[2] as f64],
            b.max[1] as f64,
        );
    }
    fn feed_mesh(&mut self, page: &TerrainPage, mut seen: Option<&mut HashSet<[u32; 3]>>) {
        for &tri in page.indices.as_chunks::<3>().0 {
            if seen.as_mut().is_some_and(|s| !s.insert(tri)) {
                continue;
            }
            let points =
                tri.map(|i| Vec3::from_array(page.vertices[i as usize].position).as_dvec3());
            for face in &mut self.faces {
                face.polygon(&points);
            }
            #[cfg(test)]
            attribution::terrain_triangle(tri);
        }
        #[cfg(test)]
        attribution::end_terrain();
    }
    fn bytes(&self, key: &str) -> Result<Vec<u8>, WorldError> {
        self.vfs.read(key).map_err(|e| resource_io(key, e))
    }
    fn visit(&mut self, tile: TerrainTile) -> Result<(), WorldError> {
        let Some([a, b]) = self.layout.tile_page_rect(tile) else {
            return Ok(());
        };
        let lo = self.layout.page_bounds(a).unwrap()[0];
        let hi = self.layout.page_bounds(b.map(|v| v - 1)).unwrap()[1];
        let rect = [
            lo.map(|n| f64::from(n) - self.max_reach),
            hi.map(|n| f64::from(n) + self.max_reach),
        ];
        if !self.intersects(rect) {
            return Ok(());
        }
        if tile.level == 0 {
            let mut top = f32::NEG_INFINITY;
            for lod in [TerrainLod::Fine, TerrainLod::Coarse] {
                let raw = self.bytes(&TerrainLayout::key(self.space, tile.coord, lod))?;
                let page = self.layout.decode_page(tile.coord, lod, &raw)?;
                top = top.max(
                    page.vertices
                        .iter()
                        .map(|v| v.position[1])
                        .fold(f32::NEG_INFINITY, f32::max),
                );
                #[cfg(test)]
                attribution::terrain_source(tile, Some(lod), None);
                self.feed_mesh(&page, None);
            }
            // Near grass roots sample this fine/coarse heightfield. Cover the
            // whole patch clip, its physical blade width, bend and height.
            let faces = &mut self.faces;
            self.patches.for_each_clip([lo, hi], |clip| {
                let reach = 4.
                    * (f64::from(clip.patch.blade_height[1]) + f64::from(clip.patch.blade_width));
                let [x0, z0] = clip.min.map(|n| f64::from(n) - reach);
                let [x1, z1] = clip.max.map(|n| f64::from(n) + reach);
                let corners = [[x0, z0], [x1, z0], [x1, z1], [x0, z1]]
                    .map(|[x, z]| DVec3::new(x, f64::from(top) + reach, z));
                for f in faces.iter_mut() {
                    f.polygon(&corners);
                }
                #[cfg(test)]
                attribution::primitive(|| {
                    serde_json::json!({
                        "kind": "grass_clip_roof", "patch": clip.patch.id, "page": tile.coord,
                        "clip": [clip.min, clip.max], "page_top": top, "reach": reach
                    })
                });
            });
        } else {
            // Small layouts have no cooked overview products.
            if self.layout.requires_overview() {
                let raw = self.bytes(&TerrainLayout::tile_key(self.space, tile))?;
                let mut seen = HashSet::new();
                for mask in 0..16 {
                    #[cfg(test)]
                    attribution::terrain_source(tile, None, Some(mask));
                    self.feed_mesh(&self.layout.decode_tile(tile, mask, &raw)?, Some(&mut seen));
                }
            }
            for z in 0..2 {
                for x in 0..2 {
                    self.visit(TerrainTile {
                        level: tile.level - 1,
                        coord: [tile.coord[0] * 2 + x, tile.coord[1] * 2 + z],
                    })?;
                }
            }
        }
        Ok(())
    }
}

/// Reads one remote corridor at a time. Missing referenced source products
/// abort the bake; callers publish only after this returns successfully.
pub fn bake(
    vfs: &Vfs,
    name: &str,
    coord: [u32; 2],
    bin_meters: f32,
    output_bytes: u64,
) -> Result<SunHorizon, WorldError> {
    SunHorizonSource::new(vfs, name)?.bake(coord, bin_meters, output_bytes)
}

/// Immutable inputs shared by outgoing sunlight certificates for one packed space.
/// Terrain and placement payloads are read along each requested page's corridor.
pub struct SunHorizonSource<'a> {
    vfs: &'a Vfs,
    name: &'a str,
    input: [u8; 32],
    bounds: Bounds,
    pages: PlacementPages,
    layout: TerrainLayout,
    sun: Sun,
    to: DVec3,
    patches: GrassPatchIndex,
    max_reach: f64,
    water: Vec<WaterSurface>,
    validated_meshes: HashSet<String>,
}

impl<'a> SunHorizonSource<'a> {
    pub fn new(vfs: &'a Vfs, name: &'a str) -> Result<Self, WorldError> {
        let input = vfs
            .packed_input_digest(PREFIX)
            .ok_or_else(|| invalid("sun horizon requires immutable packed inputs"))?;
        let world = Arc::new(WorldIndex::from_bytes(
            &vfs.read(crate::WORLD_INDEX_KEY)
                .map_err(|e| resource_io(crate::WORLD_INDEX_KEY, e))?,
        )?);
        if world
            .spaces
            .iter()
            .map(|s| &s.scene)
            .chain(world.meshes.iter().map(|m| &m.key))
            .chain(world.textures.iter().map(|t| &t.key))
            .any(|k| k.starts_with(PREFIX))
        {
            return Err(invalid(
                "authoritative world asset occupies the sun horizon namespace",
            ));
        }
        let space = world
            .space(name)
            .ok_or_else(|| invalid("unknown sun horizon space"))?;
        if world.portals.iter().any(|p| p.endpoints(name).is_some()) {
            return Err(invalid(
                "open portal transport has no exterior sun certificate",
            ));
        }
        let pages = PlacementPages::read(vfs, world.clone(), name)?;
        let layout = *pages
            .terrain_layout()
            .ok_or_else(|| invalid("sun horizon requires paged terrain"))?;
        let env = pages.read_metadata()?;
        let sun = env.sun.ok_or_else(|| invalid("missing authored sun"))?;
        let to = (-Vec3::from_array(sun.direction).normalize()).as_dvec3();
        if !to.is_finite() || to.y <= 0. {
            return Err(invalid("invalid sun direction"));
        }
        let max_reach = env
            .grass_patches
            .iter()
            .map(|g| 4. * (f64::from(g.blade_height[1]) + f64::from(g.blade_width)))
            .fold(0., f64::max);
        Ok(Self {
            vfs,
            name,
            input,
            bounds: space.bounds,
            pages,
            layout,
            sun,
            to,
            patches: GrassPatchIndex::new(env.grass_patches),
            max_reach,
            water: env.water_surfaces,
            validated_meshes: HashSet::new(),
        })
    }

    pub fn bake(
        &mut self,
        coord: [u32; 2],
        bin_meters: f32,
        output_bytes: u64,
    ) -> Result<SunHorizon, WorldError> {
        if !bin_meters.is_finite() || bin_meters <= 0. {
            return Err(invalid("invalid sun horizon interval width"));
        }
        let layout = self.layout;
        let rect = layout
            .page_bounds(coord)
            .ok_or_else(|| invalid("invalid sun horizon page"))?;
        let width = (f64::from(rect[1][0]) - f64::from(rect[0][0]))
            .max(f64::from(rect[1][1]) - f64::from(rect[0][1]));
        let bins = (width / f64::from(bin_meters)).ceil() as usize;
        if bins == 0 || (bins as u64).saturating_mul(8) > output_bytes || bins > (1 << 24) {
            return Err(invalid(
                "sun horizon interval table exceeds byte budget or shader address range",
            ));
        }
        let mut baker = Baker {
            vfs: self.vfs,
            layout,
            space: self.name,
            faces: std::array::from_fn(|s| Face::new(s, rect, self.bounds, self.to, bins)),
            patches: &self.patches,
            max_reach: self.max_reach,
        };
        baker.visit(
            layout
                .overview_root()
                .ok_or_else(|| invalid("missing terrain root"))?,
        )?;
        for water in &self.water {
            for tri in &water.triangles {
                let pts = tri.map(|i| Vec3::from_array(water.vertices[i as usize]).as_dvec3());
                for face in &mut baker.faces {
                    face.polygon(&pts);
                }
                #[cfg(test)]
                attribution::primitive(|| {
                    serde_json::json!({
                        "kind": "water_triangle", "water": water.id, "indices": tri
                    })
                });
            }
        }
        for p in self.pages.pages() {
            let b = p.bounds;
            if !baker.intersects([
                [b.min[0].into(), b.min[2].into()],
                [b.max[0].into(), b.max[2].into()],
            ]) {
                continue;
            }
            for placement in self.pages.read_page(p.id)? {
                // Validate each contributing page's referenced mesh payloads. LOD
                // decoding checks positions and the animated envelope against the
                // same descriptor that supplies the placement's conservative roof.
                if let Some(mesh) = self.pages.placement_mesh(&placement)?
                    && !self.validated_meshes.contains(&mesh.id)
                {
                    validate_caster(self.vfs, mesh)?;
                    self.validated_meshes.insert(mesh.id.clone());
                }
                let bounds = self.pages.placement_bounds(&placement)?;
                baker.caster(bounds);
                #[cfg(test)]
                attribution::primitive(|| {
                    serde_json::json!({
                        "kind": "placement_roof", "placement": placement.id,
                        "base": placement.base, "page": p.id, "bounds": bounds
                    })
                });
            }
        }
        let heights = baker.faces.map(Face::finish);
        if !heights.iter().flatten().all(|v| v.is_finite()) {
            return Err(invalid("unrepresentable horizon height"));
        }
        Ok(SunHorizon {
            version: 1,
            input: self.input,
            space: self.name.to_owned(),
            coord,
            rect,
            sun_direction: self.sun.direction,
            heights,
        })
    }
}

fn validate_caster(vfs: &Vfs, mesh: &MeshAsset) -> Result<(), WorldError> {
    let len = mesh
        .byte_len()
        .ok_or_else(|| invalid("invalid caster mesh layout"))?;
    for level in 0..mesh.lods.len() {
        let range = mesh
            .range(level)
            .ok_or_else(|| invalid("invalid caster LOD range"))?;
        let data = vfs
            .read_range_exact_measured(&mesh.key, range, len)
            .map_err(|e| resource_io(&mesh.key, e))?;
        mesh.decode_lod(level, &data.bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MeshLod;
    use mundus_vfs::Mount;

    #[test]
    fn missing_or_misbounded_caster_lod_cannot_support_a_horizon() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = Vfs::new(vec![Mount::loose(dir.path()).unwrap()]);
        let lod = MeshLod {
            vertices: 3,
            indices: 3,
            error: 0.,
        };
        let mesh = MeshAsset {
            id: "slab".into(),
            key: "slab.mesh".into(),
            bounds: Bounds {
                min: [0.; 3],
                max: [1.; 3],
            },
            lods: vec![lod, MeshLod { error: 1., ..lod }],
            skin: None,
        };
        assert!(validate_caster(&vfs, &mesh).is_err());
        let mut bytes = Vec::new();
        for p in [[0., 0., 0.], [1., 0., 0.], [0., 0., 1.]] {
            for x in p.into_iter().chain([0., 1., 0., 0., 0.]) {
                bytes.extend_from_slice(&f32::to_le_bytes(x));
            }
        }
        for index in [0u32, 1, 2] {
            bytes.extend_from_slice(&index.to_le_bytes());
        }
        let other = bytes.len();
        bytes.extend_from_within(..);
        let file = dir.path().join(&mesh.key);
        std::fs::write(&file, &bytes).unwrap();
        assert!(validate_caster(&vfs, &mesh).is_ok());
        bytes[other..other + 4].copy_from_slice(&3f32.to_le_bytes());
        std::fs::write(file, bytes).unwrap();
        assert!(validate_caster(&vfs, &mesh).is_err());
    }
}
