//! Independent CPU reference for a packed mesh ray-hit readback.
use glam::{Quat, Vec2, Vec3};
use mundus_records::{Registry, storage::RecordStore};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    BaseGeometry, Bounds, NativeWorld, PlacementPages, WORLD_INDEX_KEY, WorldIndex,
    records_native::NativeCatalog,
};
use std::{error::Error, path::Path, sync::Arc};

fn linear(s: f32) -> f32 {
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [placement, mip, triangle, b1, b2, packs @ ..] = args.as_slice() else {
        return Err("usage: check_ray_albedo PLACEMENT_ID ORIGINAL_MIP TRIANGLE BARY_U BARY_V PACK [OVERLAY ...]".into());
    };
    let vfs = Vfs::new(
        packs
            .iter()
            .map(|p| Mount::packed(Path::new(p)))
            .collect::<std::io::Result<_>>()?,
    );
    let header = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?);
    let records =
        RecordStore::open(&vfs, &Registry::default())?.ok_or("packed input has no Records")?;
    let catalog =
        NativeCatalog::build(&header, &records, &vfs, None).map_err(std::io::Error::other)?;
    let world = Arc::new(NativeWorld::new(header, Arc::new(catalog))?);
    let pages = PlacementPages::read(&vfs, world.clone(), &world.spawn.space)?;
    let sun = pages.sun().ok_or("missing sun")?;
    let space = world
        .space(&world.spawn.space)
        .ok_or("missing spawn space")?;
    let layout = pages.terrain_layout().ok_or("missing terrain layout")?;
    let eye = world.spawn.pose.translation;
    let cell = std::array::from_fn(|i| {
        ((f64::from(eye[2 * i]) - f64::from(layout.origin[i]))
            / (f64::from(layout.spacing) * f64::from(mundus_world::TerrainLayout::PAGE_CELLS)))
        .floor() as u32
    });
    let [lo, hi] = layout.page_bounds(cell).ok_or("spawn outside terrain")?;
    let bounds = Bounds {
        min: [lo[0], space.bounds.min[1], lo[1]],
        max: [hi[0], space.bounds.max[1], hi[1]],
    };
    let mut found = None;
    for page in pages.overlapping(bounds) {
        if let Some(p) = pages
            .read_page(page.id)?
            .into_iter()
            .find(|p| p.id == *placement)
        {
            found = Some(p);
            break;
        }
    }
    let placement = found.ok_or("placement absent from spawn cell pages")?;
    let base = world
        .bases()
        .iter()
        .find(|b| b.id == placement.base)
        .ok_or("unknown base")?;
    let BaseGeometry::Mesh { mesh } = &base.geometry else {
        return Err("expected mesh".into());
    };
    if !base.alpha.is_opaque() {
        return Err("expected opaque material".into());
    }
    let asset = world
        .meshes
        .iter()
        .find(|m| &m.id == mesh)
        .ok_or("unknown mesh")?;
    let read = vfs.read_range_exact_measured(
        &asset.key,
        asset.range(0).ok_or("missing LOD0")?,
        asset.byte_len().ok_or("invalid mesh layout")?,
    )?;
    let geometry = asset.decode_lod(0, &read.bytes)?;
    let tri: usize = triangle.parse()?;
    let indices = geometry
        .indices
        .as_chunks::<3>()
        .0
        .get(tri)
        .ok_or("unknown primitive")?;
    let [a, b, c] = indices.map(|i| Vec2::from_array(geometry.vertices[i as usize].uv));
    let u: f32 = b1.parse()?;
    let v: f32 = b2.parse()?;
    if !(u >= 0. && v >= 0. && u + v <= 1.000001) {
        return Err("invalid barycentrics".into());
    }
    let uv = a * (1. - u - v) + b * u + c * v;
    let [n0, n1, n2] = indices.map(|i| Vec3::from_array(geometry.vertices[i as usize].normal));
    let normal = Quat::from_array(placement.pose.rotation).normalize()
        * (n0 * (1. - u - v) + n1 * u + n2 * v).normalize();
    let cosine = normal
        .dot(-Vec3::from_array(sun.direction).normalize())
        .max(0.);
    let tex = world
        .textures
        .iter()
        .find(|t| Some(&t.id) == base.base_color_texture.as_ref())
        .ok_or("missing texture")?;
    let layout = tex.layout().ok_or("invalid texture layout")?;
    let mip: u32 = mip.parse()?;
    let tail = layout.tail(mip).ok_or("invalid texture mip")?;
    let len = u64::from(tail.width) * u64::from(tail.height) * 4;
    let data = vfs
        .read_range_exact_measured(
            &tex.key,
            tail.range.start..tail.range.start + len,
            layout.byte_len(),
        )?
        .bytes;
    let size = Vec2::new(tail.width as f32, tail.height as f32);
    let position = uv * size - 0.5;
    let lo = position.floor();
    let f = position - lo;
    let at = |offset: Vec2| {
        let p = (lo + offset).clamp(Vec2::ZERO, size - 1.).as_uvec2();
        let i = 4 * (p.y as usize * tail.width as usize + p.x as usize);
        Vec3::from_array(std::array::from_fn(|c| {
            linear(f32::from(data[i + c]) / 255.)
        }))
    };
    let rgb = at(Vec2::ZERO)
        .lerp(at(Vec2::X), f.x)
        .lerp(at(Vec2::Y).lerp(at(Vec2::ONE), f.x), f.y)
        * Vec3::from_array(base.color.map(linear));
    let incident = rgb
        * Vec3::from_array(sun.color.map(linear))
        * sun.illuminance
        * (cosine / std::f32::consts::PI);
    println!(
        "base={} texture={} original_mip={mip} size={}x{} triangle={tri} bary=[{u}, {v}] uv={:?} albedo={:?} cosine={cosine} incident={:?}",
        base.id,
        tex.id,
        tail.width,
        tail.height,
        uv.to_array(),
        rgb.to_array(),
        incident.to_array()
    );
    Ok(())
}
