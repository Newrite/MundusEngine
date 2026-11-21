use bevy::prelude::{Vec2, Vec3};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    BaseAlpha, BaseGeometry, MeshGeometry, MipTail, TextureLayout, WORLD_INDEX_KEY, WorldIndex,
};
use std::{error::Error, path::Path};

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;
pub struct Tail {
    pub layout: MipTail,
    pub bytes: Vec<u8>,
}
pub struct Inputs {
    pub mesh: MeshGeometry,
    pub faces: [u32; 6],
    pub normal: Vec3,
    pub witnesses: Vec<Witness>,
    pub tails: [Tail; 2],
    pub cutoff: f32,
}
#[derive(Clone, Copy)]
pub struct Witness {
    pub label: &'static str,
    pub point: Vec3,
    pub uv: Vec2,
    pub alpha: [f32; 2],
    pub offset_alpha: [f32; 2],
}

impl Tail {
    // Explicit LOD zero in the selected tail, straight alpha, bilinear clamp-to-edge.
    fn sample(&self, uv: Vec2) -> f32 {
        let w = self.layout.width as i32;
        let h = self.layout.height as i32;
        let at = uv * Vec2::new(w as f32, h as f32) - Vec2::splat(0.5);
        let low = at.floor();
        let frac = at - low;
        let texel = |x: i32, y: i32| {
            let idx = (y.clamp(0, h - 1) * w + x.clamp(0, w - 1)) as usize;
            f32::from(self.bytes[idx * 4 + 3]) / 255.
        };
        let x = low.x as i32;
        let y = low.y as i32;
        (1. - frac.y) * ((1. - frac.x) * texel(x, y) + frac.x * texel(x + 1, y))
            + frac.y * ((1. - frac.x) * texel(x, y + 1) + frac.x * texel(x + 1, y + 1))
    }
}

pub fn load(pack: &Path, id: &str) -> Result<Inputs> {
    let vfs = Vfs::new(vec![Mount::packed(pack)?]);
    let world = WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?;
    let base = world
        .base_objects
        .iter()
        .find(|base| base.id == id)
        .ok_or("unknown asset")?;
    let BaseAlpha::Mask { cutoff } = base.alpha else {
        return Err("expected mask".into());
    };
    let BaseGeometry::Mesh { mesh: mesh_id } = &base.geometry else {
        return Err("expected mesh".into());
    };
    let asset = world
        .meshes
        .iter()
        .find(|m| &m.id == mesh_id)
        .ok_or("missing mesh")?;
    let image = world
        .textures
        .iter()
        .find(|t| Some(&t.id) == base.base_color_texture.as_ref())
        .ok_or("missing texture")?;
    let layout = TextureLayout::new(image.width, image.height).ok_or("invalid texture layout")?;
    let tail = |mip| -> Result<Tail> {
        let range = layout.tail(mip).ok_or("missing mip")?;
        let bytes = vfs.read_range(&image.key, range.range.clone())?;
        Ok(Tail {
            layout: range,
            bytes,
        })
    };
    let tails = [tail(0)?, tail(2)?];
    let lod = asset.range(0).ok_or("missing LOD0")?;
    let mesh = asset.decode_lod(0, &vfs.read_range(&asset.key, lod.clone())?)?;
    println!(
        "pack={} base={} cutoff={cutoff} texture={} mesh={} lod0_range={lod:?} lod0_vertices={} lod0_triangles={}",
        pack.display(),
        id,
        image.key,
        asset.key,
        mesh.vertices.len(),
        mesh.indices.len() / 3
    );
    for (i, t) in tails.iter().enumerate() {
        println!(
            "world_mip={} shape={}x{} levels={} range={:?} payload={}",
            i * 2,
            t.layout.width,
            t.layout.height,
            t.layout.mip_count,
            t.layout.range,
            t.bytes.len()
        );
    }
    let (triangles, _) = mesh.indices.as_chunks::<3>();
    for (face, &tri) in triangles.iter().enumerate() {
        let points = tri.map(|i| Vec3::from_array(mesh.vertices[i as usize].position));
        let Some(normal) = (points[1] - points[0])
            .cross(points[2] - points[0])
            .try_normalize()
        else {
            continue;
        };
        let uvs = tri.map(|i| Vec2::from_array(mesh.vertices[i as usize].uv));
        let mut candidates = [None; 4];
        for v in 2..48 {
            for u in 2..48 - v {
                let bary = [(48 - u - v) as f32 / 48., u as f32 / 48., v as f32 / 48.];
                let uv = uvs[0] * bary[0] + uvs[1] * bary[1] + uvs[2] * bary[2];
                let alpha = tails.each_ref().map(|t| t.sample(uv));
                if alpha.iter().any(|&a| (a - cutoff).abs() < 0.03) {
                    continue;
                }
                let class = usize::from(alpha[0] >= cutoff) * 2 + usize::from(alpha[1] >= cutoff);
                if candidates[class].is_none() {
                    let offset_alpha = tails
                        .each_ref()
                        .map(|t| t.sample(uv + Vec2::new(1.0, -1.0)));
                    candidates[class] = Some(Witness {
                        label: ["open/open", "open/solid", "solid/open", "solid/solid"][class],
                        point: points[0] * bary[0] + points[1] * bary[1] + points[2] * bary[2],
                        uv,
                        alpha,
                        offset_alpha,
                    });
                }
            }
        }
        if !candidates.iter().all(Option::is_some) {
            continue;
        }
        let center = (points[0] + points[1] + points[2]) / 3.;
        let radius = points
            .iter()
            .map(|p| p.distance(center))
            .fold(0.0, f32::max);
        let decoy = triangles.iter().enumerate().find(|(_, tri)| {
            // A separating axis through this face's AABB keeps all four rays
            // clear of a second real triangle in the same indexed BLAS.
            (0..3).any(|a| {
                tri.iter()
                    .all(|&i| mesh.vertices[i as usize].position[a] > center[a] + radius + 0.04)
            })
        });
        let Some((decoy_face, decoy)) = decoy else {
            continue;
        };
        let faces = [decoy[0], decoy[1], decoy[2], tri[0], tri[1], tri[2]];
        let witnesses: Vec<_> = candidates.into_iter().flatten().collect();
        println!(
            "source_primitives=[{decoy_face},{face}] source_indices={faces:?} local_normal={normal:?}"
        );
        for w in &witnesses {
            println!(
                "witness={} uv={:?} cpu_alpha={:?} clamped_offset_alpha={:?}",
                w.label, w.uv, w.alpha, w.offset_alpha
            );
        }
        return Ok(Inputs {
            mesh,
            faces,
            normal,
            witnesses,
            tails,
            cutoff,
        });
    }
    Err("no real face exhibits all four fine/coarse mask transitions".into())
}
