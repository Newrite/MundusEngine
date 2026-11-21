use super::Settings;
use crate::ModelSlots;
use bevy::{mesh::VertexAttributeValues, prelude::*};
use mundus_vfs::Vfs;
use mundus_world::{
    BaseGeometry, Bounds, PlacementPages, Pose, Primitive, Space, SpaceScene, Sun, WorldIndex,
};
use std::{collections::HashMap, io, time::Instant};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Product {
    Box([u32; 3]),
    Cylinder(u32, u32),
    Sphere(u32),
    Mesh(usize),
}

impl From<Primitive> for Product {
    fn from(shape: Primitive) -> Self {
        match shape {
            Primitive::Box { size } => Self::Box(size.map(f32::to_bits)),
            Primitive::Cylinder { radius, height } => {
                Self::Cylinder(radius.to_bits(), height.to_bits())
            }
            Primitive::Sphere { radius } => Self::Sphere(radius.to_bits()),
        }
    }
}

pub(super) struct Geometry {
    pub key: Product,
    pub vertices: Vec<u8>,
    pub first_face: u32,
}

pub(super) struct Instance {
    pub product: usize,
    pub transform: [f32; 12],
}

pub(super) struct Room {
    pub products: Vec<Geometry>,
    pub instances: Vec<Instance>,
    pub normals: Vec<u8>,
    pub materials: Vec<u8>,
    pub sun: Sun,
    pub bounds: Bounds,
}

struct Builder<'a> {
    vfs: &'a Vfs,
    world: &'a WorldIndex,
    remaining: u64,
    keys: HashMap<Product, usize>,
    payload_read: u64,
    room: Room,
}

impl Builder<'_> {
    fn add(&mut self, key: Product, pose: Pose, albedo: [f32; 3], kind: u32) -> Result<(), String> {
        let product = if let Some(&slot) = self.keys.get(&key) {
            slot
        } else {
            let (positions, indices) = match key {
                Product::Mesh(slot) => {
                    let asset = &self.world.meshes[slot];
                    let range = asset.range(0).ok_or("invalid mesh LOD0 layout")?;
                    let total = asset.byte_len().ok_or("invalid mesh payload length")?;
                    let read_bound =
                        Vfs::range_read_bound(range.clone(), total).ok_or("invalid mesh range")?;
                    let expanded = u64::from(asset.lods[0].indices) * 18;
                    if read_bound.saturating_mul(3).saturating_add(expanded) > self.remaining {
                        return Err("mesh exceeds remaining geometry working-set budget".into());
                    }
                    let read = self
                        .vfs
                        .read_range_exact_measured(&asset.key, range, total)
                        .map_err(|e| e.to_string())?;
                    self.payload_read += read.payload_bytes_read;
                    let g = asset
                        .decode_lod(0, &read.bytes)
                        .map_err(|e| e.to_string())?;
                    (
                        g.vertices.into_iter().map(|v| v.position).collect(),
                        g.indices,
                    )
                }
                _ => {
                    let mesh = match key {
                        Product::Box(size) => Mesh::from(Cuboid::from_size(Vec3::from_array(
                            size.map(f32::from_bits),
                        ))),
                        Product::Sphere(radius) => Mesh::from(Sphere::new(f32::from_bits(radius))),
                        Product::Cylinder(radius, height) => Mesh::from(Cylinder::new(
                            f32::from_bits(radius),
                            f32::from_bits(height),
                        )),
                        Product::Mesh(_) => unreachable!(),
                    };
                    let Some(VertexAttributeValues::Float32x3(positions)) =
                        mesh.attribute(Mesh::ATTRIBUTE_POSITION)
                    else {
                        return Err("primitive has no triangle positions".into());
                    };
                    (
                        positions.clone(),
                        mesh.indices()
                            .ok_or("unindexed primitive")?
                            .iter()
                            .map(|i| i as u32)
                            .collect(),
                    )
                }
            };
            // BLAS input uses one expanded float3 per corner; hit shading needs one
            // local geometric normal per triangle. Instances share both products.
            let vertex_bytes = indices.len() * 12;
            let face_bytes = (indices.len() / 3) * 16;
            // The normal table grows geometrically across products.
            self.remaining = self
                .remaining
                .checked_sub((vertex_bytes + 2 * face_bytes) as u64)
                .ok_or("geometry working-set budget exceeded")?;
            let first_face =
                u32::try_from(self.room.normals.len() / 16).map_err(|e| e.to_string())?;
            let mut vertices = Vec::with_capacity(vertex_bytes);
            self.room.normals.reserve(face_bytes);
            for triangle in indices.chunks_exact(3) {
                let [a, b, c] =
                    std::array::from_fn(|i| Vec3::from_array(positions[triangle[i] as usize]));
                for p in [a, b, c] {
                    write_floats(&mut vertices, p.to_array());
                }
                write_floats(
                    &mut self.room.normals,
                    (b - a)
                        .cross(c - a)
                        .normalize_or_zero()
                        .extend(0.)
                        .to_array(),
                );
            }
            let slot = self.room.products.len();
            self.keys.insert(key, slot);
            self.room.products.push(Geometry {
                key,
                vertices,
                first_face,
            });
            slot
        };
        let matrix = crate::transform(pose)
            .to_matrix()
            .transpose()
            .to_cols_array();
        self.room.instances.push(Instance {
            product,
            transform: matrix[..12].try_into().unwrap(),
        });
        let first_face = self.room.products[product].first_face;
        write_floats(&mut self.room.materials, albedo);
        self.room.materials.extend_from_slice(&kind.to_le_bytes());
        self.room
            .materials
            .extend_from_slice(&first_face.to_le_bytes());
        self.room.materials.extend_from_slice(&[0; 12]);
        Ok(())
    }
}

pub(super) fn write_floats<const N: usize>(bytes: &mut Vec<u8>, values: [f32; N]) {
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
}

pub(super) fn linear([r, g, b]: [f32; 3]) -> [f32; 3] {
    let c = Color::srgb(r, g, b).to_linear();
    [c.red, c.green, c.blue]
}

pub(super) fn load(
    vfs: &Vfs,
    world: &WorldIndex,
    slots: &ModelSlots,
    space: &Space,
    settings: Settings,
) -> Result<Room, String> {
    let start = Instant::now();
    let pages = PlacementPages::index_key(&world.id, &space.id);
    match vfs.resource_len(&pages) {
        Ok(_) => return Err("placement pages require revisioned ray geometry admission".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    let len = vfs.resource_len(&space.scene).map_err(|e| e.to_string())?;
    if len > settings.scene_read_bytes {
        return Err("room record exceeds scene_read_bytes".into());
    }
    let scene_bytes = vfs
        .read_range_exact_measured(&space.scene, 0..len, len)
        .map_err(|e| e.to_string())?;
    let scene = SpaceScene::from_bytes(&scene_bytes.bytes).map_err(|e| e.to_string())?;
    drop(scene_bytes);
    let extent = Vec3::from_array(space.bounds.max) - Vec3::from_array(space.bounds.min);
    if !extent.length().is_finite() || extent.min_element() <= 0. {
        return Err("room bounds cannot address a finite 3D irradiance field".into());
    }
    scene
        .check_in_space(
            space,
            world.representation,
            |id| slots.bases.get(id).map(|&i| &world.base_objects[i]),
            |id| slots.meshes.get(id).map(|&i| &world.meshes[i]),
        )
        .map_err(|e| e.to_string())?;
    if scene.terrain.is_some()
        || scene.terrain_pages.is_some()
        || !scene.grass_patches.is_empty()
        || !scene.water_surfaces.is_empty()
    {
        return Err("terrain, grass or water lacks complete ray geometry".into());
    }
    let sun = scene.sun.ok_or("room has no authored bounce source")?;
    let portals = world.portals.iter().filter_map(|p| {
        p.endpoints(&space.id)
            .map(|(e, _)| (e.pose, p.frame_half_size))
    });
    let count = scene.placements.len() + portals.clone().count();
    // Vulkan's instance custom index has 24 bits; the selected device can
    // impose a lower TLAS capacity, checked before any acceleration build.
    if count == 0 || count > (1 << 24) {
        return Err("room geometry cannot be addressed by a TLAS instance index".into());
    }
    let atlas_bytes = settings.grid.into_iter().map(u64::from).product::<u64>() * 48;
    let remaining = settings
        .geometry_bytes
        .checked_sub(count as u64 * 256 + atlas_bytes)
        .ok_or("instance tables exceed geometry budget")?;
    let mut b = Builder {
        vfs,
        world,
        remaining,
        keys: HashMap::new(),
        payload_read: len,
        room: Room {
            products: Vec::new(),
            instances: Vec::with_capacity(count),
            normals: Vec::new(),
            materials: Vec::with_capacity(count * 32),
            sun,
            bounds: space.bounds,
        },
    };
    for p in &scene.placements {
        let base = &world.base_objects[slots.bases[&p.base]];
        if !base.alpha.is_opaque() {
            return Err("masked or blended surface lacks validated ray visibility".into());
        }
        let key = match &base.geometry {
            BaseGeometry::Primitive { primitive } => (*primitive).into(),
            BaseGeometry::Mesh { mesh } => {
                let i = slots.meshes[mesh];
                if world.meshes[i].skin.is_some() {
                    return Err("skinned surface lacks ray pose".into());
                }
                Product::Mesh(i)
            }
        };
        // Opaque textured surfaces fully occlude sunlight. Until hit UV sampling
        // is available, their reflected radiance is unknown, not a flat tint.
        b.add(
            key,
            p.pose,
            linear(base.color),
            u32::from(base.base_color_texture.is_some()),
        )?;
    }
    // A ray reaching either side of a portal could see an adjacent scene. A
    // conservative aperture slab excludes that sample from diffuse and sun visibility.
    for (pose, [x, y]) in portals {
        b.add(
            Product::from(Primitive::Box {
                size: [2. * x, 2. * y, 0.02],
            }),
            pose,
            [0.; 3],
            2,
        )?;
    }
    let bytes = settings.geometry_bytes - b.remaining;
    let cpu_geometry_bytes = b
        .room
        .products
        .iter()
        .map(|g| g.vertices.capacity())
        .sum::<usize>()
        + b.room.normals.capacity()
        + b.room.materials.capacity()
        + b.room.instances.capacity() * size_of::<Instance>()
        + b.room.products.capacity() * size_of::<Geometry>();
    info!(
        "ray_irradiance source space={} placements={} products={} portals={} triangles={} vfs_payload_bytes={} geometry_charge_bytes={} cpu_geometry_bytes={cpu_geometry_bytes} atlas_bytes={atlas_bytes} cpu_ms={:.3}",
        space.id,
        scene.placements.len(),
        b.room.products.len(),
        count - scene.placements.len(),
        b.room.normals.len() / 16,
        b.payload_read,
        bytes,
        start.elapsed().as_secs_f64() * 1000.
    );
    Ok(b.room)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SceneIndex;
    use mundus_vfs::Mount;
    use mundus_world::WORLD_INDEX_KEY;
    use std::{path::Path, sync::Arc};

    #[test]
    fn mounted_geometry_preserves_placement_transform_and_cooked_triangles() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let vfs = Vfs::new(vec![Mount::loose(&path).unwrap()]);
        let index = SceneIndex::new(Arc::new(
            WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap(),
        ));
        let read = |name, settings| {
            load(
                &vfs,
                &index.0,
                &index.2,
                index.space(name).unwrap(),
                settings,
            )
        };
        let room = read("observatory", Settings::default()).unwrap();
        let mesh = &index.0.meshes[index.2.meshes["sculpture"]];
        let cooked = room
            .products
            .iter()
            .find(|p| p.key == Product::Mesh(index.2.meshes["sculpture"]))
            .unwrap();
        assert_eq!(cooked.vertices.len() / 12, mesh.lods[0].indices as usize);
        let floor = &room.instances[0];
        assert_eq!(
            [floor.transform[3], floor.transform[7], floor.transform[11]],
            [3.4, -0.2, 0.]
        );
        assert!(room.products.len() < room.instances.len());
        assert_eq!(room.materials.len(), 32 * room.instances.len());
        assert!(
            read("courtyard", Settings::default())
                .err()
                .unwrap()
                .contains("terrain")
        );
        assert!(
            read(
                "observatory",
                Settings {
                    geometry_bytes: 4096,
                    ..Default::default()
                }
            )
            .is_err()
        );
    }
}
