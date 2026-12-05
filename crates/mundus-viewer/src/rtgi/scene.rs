use super::exterior::{Input, overlaps};
use super::{
    Settings, authored::Placed, deformed_skin::PoseLease, environment::Environment,
    exterior::Region,
};
use crate::ModelSlots;
use crate::terrain::ray::{TerrainRayGeometry, TerrainRayKey};
use bevy::{mesh::VertexAttributeValues, prelude::*};
use mundus_vfs::Vfs;
use mundus_world::{
    BaseGeometry, Bounds, NativeWorld, PlacementPages, Pose, Primitive, Space, SpaceScene, Sun,
};
use std::sync::Arc;
use std::{collections::HashMap, io, time::Instant};

/// Placements from the admitted whole-room raster scene. Skin and unverified
/// mesh LODs are represented by their conservative draw bounds.
pub(crate) struct MountedSkinScene {
    pub(crate) placements: Box<[Placed]>,
    pub(crate) sun: Option<Sun>,
    pub(crate) scene_bytes: u64,
    pub(crate) _charge: super::environment::Charge,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Product {
    Box([u32; 3]),
    Cylinder(u32, u32),
    Sphere(u32),
    Mesh(usize),
    /// Traversal exposes these triangles even when opaque and masked instances share source vertices.
    MaskedMesh(usize),
    SkinnedPose(u64),
    Terrain(TerrainRayKey),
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
    pub exact_shadow_pages: bool,
    pub products: Vec<Geometry>,
    pub instances: Vec<Instance>,
    pub normals: Vec<u8>,
    pub materials: Vec<u8>,
    pub sun: Sun,
    pub bounds: Bounds,
    pub domain: Bounds,
    pub world: Bounds,
    pub terrain_colors: Vec<u8>,
    pub unknown: Vec<u8>,
    /// Grass bounds form a suffix. All other unknown casters remain mandatory.
    pub grass_boxes: usize,
    pub horizon: Vec<u8>,
    pub corners: Vec<u8>,
}

struct Builder<'a> {
    material: Option<super::albedo::Selection>,
    vfs: &'a Vfs,
    world: &'a NativeWorld,
    remaining: u64,
    keys: HashMap<Product, usize>,
    payload_read: u64,
    room: Room,
}

impl Room {
    pub(super) fn unknown_count(&self, grass_disjoint: bool) -> usize {
        self.unknown.len() / 32 - if grass_disjoint { self.grass_boxes } else { 0 }
    }
}

impl Builder<'_> {
    fn add(&mut self, key: Product, pose: Pose, albedo: [f32; 3], kind: u32) -> Result<(), String> {
        let product = if let Some(&slot) = self.keys.get(&key) {
            slot
        } else {
            let (positions, indices) = match key {
                Product::Mesh(slot) | Product::MaskedMesh(slot) => {
                    let asset = &self.world.meshes()[slot];
                    let range = asset.range(0).ok_or("invalid mesh LOD0 layout")?;
                    let total = asset.byte_len().ok_or("invalid mesh payload length")?;
                    let read_bound =
                        Vfs::range_read_bound(range.clone(), total).ok_or("invalid mesh range")?;
                    let indices = u64::from(asset.lods[0].indices);
                    let corner_bytes = if self.material.is_some_and(|s| {
                        s.mesh == slot && s.alpha.is_opaque() == matches!(key, Product::Mesh(_))
                    }) {
                        indices * 24
                    } else {
                        0
                    };
                    // Keep the retained UV/normal table charged while the
                    // compressed read, decoded mesh and BLAS input coexist.
                    self.remaining = self
                        .remaining
                        .checked_sub(corner_bytes)
                        .ok_or("rigid corner attributes exceed geometry budget")?;
                    let expanded = indices * 18;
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
                    if corner_bytes != 0 {
                        self.room.corners.reserve_exact(
                            usize::try_from(corner_bytes).map_err(|e| e.to_string())?,
                        );
                        for &index in &g.indices {
                            let v = g.vertices[index as usize];
                            write_floats(
                                &mut self.room.corners,
                                [v.uv[0], v.uv[1], v.normal[0], v.normal[1], v.normal[2], 0.],
                            );
                        }
                    }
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
                        Product::Mesh(_)
                        | Product::MaskedMesh(_)
                        | Product::SkinnedPose(_)
                        | Product::Terrain(_) => {
                            unreachable!()
                        }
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
            self.geometry(key, &positions, &indices)?
        };
        self.instance(product, pose, albedo, kind);
        Ok(())
    }

    fn geometry(
        &mut self,
        key: Product,
        positions: &[[f32; 3]],
        indices: &[u32],
    ) -> Result<usize, String> {
        // BLAS input uses one expanded float3 per corner; hit shading needs one
        // local geometric normal per triangle. Instances share both products.
        let vertex_bytes = indices.len() * 12;
        let face_bytes = (indices.len() / 3) * 16;
        // The normal table grows geometrically across products.
        self.remaining = self
            .remaining
            .checked_sub((vertex_bytes + 2 * face_bytes) as u64)
            .ok_or("geometry working-set budget exceeded")?;
        let first_face = u32::try_from(self.room.normals.len() / 16).map_err(|e| e.to_string())?;
        let mut vertices = Vec::with_capacity(vertex_bytes);
        self.room.normals.reserve(face_bytes);
        for &triangle in indices.as_chunks::<3>().0 {
            let [a, b, c] = triangle.map(|index| Vec3::from_array(positions[index as usize]));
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
        self.keys.insert(key.clone(), slot);
        self.room.products.push(Geometry {
            key,
            vertices,
            first_face,
        });
        Ok(slot)
    }

    fn skin(&mut self, lease: &PoseLease, bounds: Bounds, color: [f32; 3]) -> Result<(), String> {
        let asset = &self.world.meshes()[lease.source().1];
        let range = asset.range(0).ok_or("invalid skinned LOD0 layout")?;
        let full = asset.byte_len().ok_or("invalid skinned payload length")?;
        let read_bound =
            Vfs::range_read_bound(range.clone(), full).ok_or("invalid skinned range")?;
        let lod = asset.lods[0];
        // Range scratch, decoded skin/layout, positioned vertices, and the
        // expanded corner and normal tables can coexist on the worker.
        let needed = read_bound
            .saturating_mul(3)
            .saturating_add(u64::from(lod.vertices) * 12)
            .saturating_add(u64::from(lod.indices) * 24);
        if needed > self.remaining {
            return Err("skin exceeds remaining geometry working-set budget".into());
        }
        let read = self
            .vfs
            .read_range_exact_measured(&asset.key, range, full)
            .map_err(|e| e.to_string())?;
        self.payload_read += read.payload_bytes_read;
        let geometry = asset
            .decode_lod(0, &read.bytes)
            .map_err(|e| e.to_string())?;
        let skin = geometry.skin.ok_or("missing skinned influences")?;
        let positions = lease
            .positions(
                geometry
                    .vertices
                    .into_iter()
                    .map(|v| v.position)
                    .zip(skin.influences),
                bounds,
            )
            .ok_or("posed vertices exceed validated animation bounds")?;
        let epoch = lease.generation;
        let product = self.geometry(Product::SkinnedPose(epoch), &positions, &geometry.indices)?;
        self.instance(product, Pose::IDENTITY, linear(color), 0);
        info!(
            "ray_irradiance skin_pose_geometry epoch={epoch} faces={} read_bytes={} vertex_bytes={}",
            geometry.indices.len() / 3,
            read.payload_bytes_read,
            self.room.products[product].vertices.len()
        );
        Ok(())
    }

    fn instance(&mut self, product: usize, pose: Pose, albedo: [f32; 3], kind: u32) {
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
        let cutoff = self.material.and_then(|s| match s.alpha {
            mundus_world::BaseAlpha::Mask { cutoff } if kind == 5 => Some(cutoff),
            _ => None,
        });
        write_floats(&mut self.room.materials, [cutoff.unwrap_or(0.), 0., 0.]);
    }

    fn terrain(&mut self, key: TerrainRayKey, g: &TerrainRayGeometry) -> Result<(), String> {
        let bytes = g.indices.len() as u64 * 16;
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or("terrain colors exceed geometry budget")?;
        let slot = self.geometry(Product::Terrain(key), &g.positions, &g.indices)?;
        for &index in &g.indices {
            write_floats(
                &mut self.room.terrain_colors,
                Vec3::from_array(g.albedo[index as usize])
                    .extend(0.)
                    .to_array(),
            );
        }
        self.instance(slot, Pose::IDENTITY, [1.; 3], 3);
        Ok(())
    }

    fn unknown_box(&mut self, bounds: Bounds) -> Result<(), String> {
        if overlaps(bounds, self.room.domain) {
            self.remaining = self
                .remaining
                .checked_sub(64)
                .ok_or("unknown region metadata exceeds geometry budget")?;
            write_floats(
                &mut self.room.unknown,
                Vec3::from_array(bounds.min).extend(0.).to_array(),
            );
            write_floats(
                &mut self.room.unknown,
                Vec3::from_array(bounds.max).extend(0.).to_array(),
            );
        }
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

fn mounted(placements: Vec<mundus_world::Placement>, slots: &ModelSlots) -> Vec<Placed> {
    placements
        .into_iter()
        .map(|p| Placed {
            base: slots.bases[&p.base],
            pose: p.pose,
            bounds: None,
        })
        .collect()
}

pub(super) fn load(
    vfs: &Vfs,
    world: &NativeWorld,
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
    scene
        .check_in_space(
            space,
            world.representation,
            |id| slots.bases.get(id).map(|&i| &world.render_bases()[i]),
            |id| slots.meshes.get(id).map(|&i| &world.meshes()[i]),
        )
        .map_err(|e| e.to_string())?;
    if scene.terrain.is_some()
        || scene.terrain_pages.is_some()
        || !scene.grass_patches.is_empty()
        || !scene.water_surfaces.is_empty()
    {
        return Err("terrain, grass or water lacks complete ray geometry".into());
    }
    assemble(
        vfs,
        world,
        slots,
        space,
        settings,
        Read {
            meshes: MeshCoverage::Cooked,
            skin_pose: None,
            material: None,
            placements: &mounted(scene.placements, slots),
            sun: scene.sun,
            bytes: len,
            start,
        },
        None,
    )
}

pub(super) struct Sources<'a> {
    pub stamp: &'a std::sync::OnceLock<Option<[u8; 32]>>,
    pub material: Option<HitMaterial>,
}

pub(super) enum HitMaterial {
    Textured(super::albedo::Selection),
    UnknownOpacity(usize),
}

pub(super) fn paged(
    vfs: &Vfs,
    world: &NativeWorld,
    slots: &ModelSlots,
    space: &Space,
    settings: Settings,
    input: &Input,
    sources: Sources,
) -> Result<Room, String> {
    let start = Instant::now();
    let mut total = 0u64;
    for &i in input.pages.iter() {
        total = total
            .checked_add(input.source.pages()[i].byte_len())
            .ok_or("ray page byte overflow")?;
    }
    if total > settings.scene_read_bytes {
        return Err("selected placement bytes exceed scene_read_bytes".into());
    }
    let horizon = super::horizon::read(vfs, sources.stamp, &space.id, input, &settings, total);
    let settings = Settings {
        // The little-endian upload table coexists with the near-scene working set.
        geometry_bytes: settings.geometry_bytes - horizon.capacity() as u64,
        ..settings
    };
    let mut placements = Vec::new();
    let mut decoded = 0;
    for &slot in input.pages.iter() {
        let records = input
            .source
            .read_page(input.source.pages()[slot].id)
            .map_err(|e| e.to_string())?;
        decoded += records.len();
        for p in records {
            let bounds = input
                .source
                .placement_bounds(&p)
                .map_err(|e| e.to_string())?;
            if overlaps(bounds, input.region.domain) {
                placements.push(Placed {
                    base: slots.bases[&p.base],
                    pose: p.pose,
                    bounds: Some(bounds),
                });
            }
        }
    }
    info!(
        "ray_irradiance pages space={} selected={} decoded={} contributing={} payload_bytes={total} environment_record_reads=0 environment_bounds_bytes={} full_scene_read=false",
        space.id,
        input.pages.len(),
        decoded,
        placements.len(),
        input.environment.bytes()
    );
    let direct_shadow = settings.direct_sun.is_some() && input.exact_shadow_pages;
    let mut room = assemble(
        vfs,
        world,
        slots,
        space,
        settings,
        Read {
            meshes: MeshCoverage::Cooked,
            skin_pose: None,
            material: sources.material,
            placements: &placements,
            sun: input.source.sun(),
            bytes: total,
            start,
        },
        Some(Local {
            region: input.region,
            terrain: input.terrain.as_ref(),
            environment: &input.environment,
        }),
    )?;
    // Portal markers, unresolved opacity and alpha-tested candidates need an
    // independent direct-ray policy. Preserve the GI scene for its own queries.
    room.exact_shadow_pages = direct_shadow
        && room.materials.chunks_exact(32).all(|entry| {
            matches!(
                u32::from_le_bytes(entry[12..16].try_into().unwrap()),
                0 | 1 | 4
            )
        });
    room.horizon = horizon;
    Ok(room)
}

pub(super) fn mounted_skin(
    vfs: &Vfs,
    world: &NativeWorld,
    slots: &ModelSlots,
    space: &Space,
    settings: Settings,
    source: &MountedSkinScene,
    skin_pose: Option<&PoseLease>,
) -> Result<Room, String> {
    if source.scene_bytes > settings.scene_read_bytes {
        return Err("room record exceeds scene_read_bytes".into());
    }
    assemble(
        vfs,
        world,
        slots,
        space,
        settings,
        Read {
            meshes: MeshCoverage::SingleLod,
            skin_pose,
            material: None,
            placements: &source.placements,
            sun: source.sun,
            bytes: 0,
            start: Instant::now(),
        },
        None,
    )
}

pub(super) fn authored(
    vfs: &Vfs,
    world: &NativeWorld,
    slots: &ModelSlots,
    space: &Space,
    settings: Settings,
    source: &super::authored::Input,
) -> Result<Room, String> {
    let read = Read {
        meshes: MeshCoverage::BoundsOnly,
        skin_pose: None,
        material: None,
        placements: &source.manifest.placements,
        sun: source.sun,
        bytes: 0,
        start: Instant::now(),
    };
    assemble(
        vfs,
        world,
        slots,
        space,
        settings,
        read,
        Some(Local {
            region: source.region,
            terrain: source.terrain.as_ref(),
            environment: &source.manifest.context.environment,
        }),
    )
}

struct Local<'a> {
    region: Region,
    terrain: Option<&'a (TerrainRayKey, Arc<TerrainRayGeometry>)>,
    environment: &'a Environment,
}

enum MeshCoverage {
    Cooked,
    SingleLod,
    BoundsOnly,
}

struct Read<'a> {
    meshes: MeshCoverage,
    skin_pose: Option<&'a PoseLease>,
    material: Option<HitMaterial>,
    placements: &'a [Placed],
    sun: Option<Sun>,
    bytes: u64,
    start: Instant,
}

fn assemble(
    vfs: &Vfs,
    world: &NativeWorld,
    slots: &ModelSlots,
    space: &Space,
    settings: Settings,
    input: Read<'_>,
    local: Option<Local<'_>>,
) -> Result<Room, String> {
    let Read {
        meshes,
        skin_pose,
        material,
        placements,
        sun,
        bytes: len,
        start,
    } = input;
    let extent = Vec3::from_array(space.bounds.max) - Vec3::from_array(space.bounds.min);
    if !extent.length().is_finite() || extent.min_element() <= 0. {
        return Err("room bounds cannot address a finite 3D irradiance field".into());
    }
    let sun = sun.ok_or("room has no authored bounce source")?;
    let (material, uncertain_caster) = match material {
        Some(HitMaterial::Textured(s)) if placements.iter().any(|p| p.base == s.base) => {
            (Some(s), None)
        }
        Some(HitMaterial::UnknownOpacity(base)) => (None, Some(base)),
        _ => (None, None),
    };
    let portals = world.portals.iter().filter_map(|p| {
        p.endpoints(&space.id)
            .map(|(e, _)| (e.pose, p.frame_half_size))
    });
    let portal_count = portals.clone().count();
    let count = placements.len()
        + portal_count
        + usize::from(local.as_ref().is_some_and(|p| p.terrain.is_some()));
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
        material,
        vfs,
        world,
        remaining,
        keys: HashMap::new(),
        payload_read: len,
        room: Room {
            exact_shadow_pages: false,
            products: Vec::new(),
            instances: Vec::with_capacity(count),
            normals: Vec::new(),
            materials: Vec::with_capacity(count * 32),
            sun,
            bounds: local.as_ref().map_or(space.bounds, |p| p.region.field),
            domain: local.as_ref().map_or(space.bounds, |p| p.region.domain),
            world: space.bounds,
            terrain_colors: Vec::new(),
            unknown: Vec::new(),
            grass_boxes: 0,
            horizon: Vec::new(),
            corners: Vec::new(),
        },
    };
    for (ordinal, p) in placements.iter().enumerate() {
        let base_slot = p.base;
        let base = &world.render_bases()[base_slot];
        if p.bounds.is_some_and(|bounds| {
            !Vec3::from_array(bounds.min).is_finite() || !Vec3::from_array(bounds.max).is_finite()
        }) {
            return Err("placement draw bounds are not finite".into());
        }
        if p.bounds
            .is_some_and(|bounds| !overlaps(bounds, b.room.domain))
        {
            continue;
        }
        let selected = material.is_some_and(|s| s.base == base_slot);
        let masked = selected && matches!(base.alpha, mundus_world::BaseAlpha::Mask { .. });
        if !base.alpha.is_opaque() && !masked {
            b.unknown_box(p.bounds.ok_or("surface lacks validated ray visibility")?)?;
            continue;
        }
        let key = match &base.geometry {
            BaseGeometry::Primitive { primitive } => (*primitive).into(),
            BaseGeometry::Mesh { mesh } => {
                let i = slots.meshes[mesh];
                let asset = &world.meshes()[i];
                if let Some(pose) = skin_pose.filter(|lease| lease.source() == (ordinal, i))
                    && let Some(bounds) = p.bounds
                    && base.alpha.is_opaque()
                    && base.base_color_texture.is_none()
                {
                    match b.skin(pose, bounds, base.color) {
                        Ok(()) => continue,
                        Err(reason) => info!(
                            "ray_irradiance skin_pose_fallback epoch={} reason={reason}",
                            pose.generation
                        ),
                    }
                }
                // Skin has an animation envelope. Direct editor draws and selectable
                // mounted LODs likewise have no exact triangle receipt for this field.
                if asset.skin.is_some()
                    || matches!(meshes, MeshCoverage::BoundsOnly)
                    || matches!(meshes, MeshCoverage::SingleLod) && asset.lods.len() != 1
                {
                    b.unknown_box(p.bounds.ok_or("mesh lacks conservative ray bounds")?)?;
                    continue;
                }
                if masked {
                    Product::MaskedMesh(i)
                } else {
                    Product::Mesh(i)
                }
            }
            BaseGeometry::MeshParts { .. } => {
                b.unknown_box(
                    p.bounds
                        .ok_or("multipart mesh lacks conservative ray bounds")?,
                )?;
                continue;
            }
        };
        // Every opaque surface occludes sunlight. Textured diffuse requires
        // the confirmed raster material and its indexed hit attributes.
        b.add(
            key,
            p.pose,
            linear(base.color),
            if masked {
                5
            } else if uncertain_caster == Some(base_slot) {
                2
            } else if selected {
                4
            } else {
                u32::from(base.base_color_texture.is_some())
            },
        )?;
    }
    if let Some(input) = local {
        if let Some((key, geometry)) = input.terrain {
            b.terrain(key.clone(), geometry)?;
        }
        let (water, grass) = input
            .environment
            .bounds
            .split_at(input.environment.water_count);
        for &bounds in water {
            b.unknown_box(bounds)?;
        }
        let before = b.room.unknown.len();
        for &bounds in grass {
            b.unknown_box(bounds)?;
        }
        b.room.grass_boxes = (b.room.unknown.len() - before) / 32;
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
    if b.room.instances.is_empty() {
        return Err("no admitted ray triangles in selected region".into());
    }
    let bytes = settings.geometry_bytes - b.remaining;
    let terrain_triangles = b.room.terrain_colors.len() / 48;
    let unknown_boxes = b.room.unknown.len() / 32;
    let cpu_geometry_bytes = b
        .room
        .products
        .iter()
        .map(|g| g.vertices.capacity())
        .sum::<usize>()
        + b.room.normals.capacity()
        + b.room.materials.capacity()
        + b.room.terrain_colors.capacity()
        + b.room.unknown.capacity()
        + b.room.corners.capacity()
        + b.room.instances.capacity() * size_of::<Instance>()
        + b.room.products.capacity() * size_of::<Geometry>();
    info!(
        "ray_irradiance source space={} placements={} products={} portals={portal_count} triangles={} terrain_triangles={terrain_triangles} unknown_boxes={unknown_boxes} vfs_payload_bytes={} geometry_charge_bytes={} cpu_geometry_bytes={cpu_geometry_bytes} atlas_bytes={atlas_bytes} cpu_ms={:.3}",
        space.id,
        placements.len(),
        b.room.products.len(),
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
    use mundus_world::{
        MeshAsset, Placement, SkinLayout, WORLD_INDEX_KEY, WorldIndex,
        records_native::authoring::{AuthoredGeometry, AuthoredMaterial, NativeAuthoring},
    };
    use std::{fs, path::Path, sync::Arc};

    #[test]
    fn mounted_skin_bounds_keep_unrelated_triangles_in_loose_and_packed_rooms() {
        use crate::rtgi::environment::EnvironmentBudget;
        use crate::stream::read_mounted_skin_test_scene;

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/rtgi-wall");
        let original = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
        let mut world = WorldIndex::from_bytes(&original.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let actor = MeshAsset {
            tangents: false,
            id: "actor".into(),
            key: "world/portal-lab/meshes/actor.mesh".into(),
            bounds: Bounds {
                min: [-0.25, -0.5, -0.75],
                max: [1., 0.5, 0.25],
            },
            skin: Some(SkinLayout {
                joint_count: 5,
                rig_bytes: 1,
                palette_translation_bound: 2.,
            }),
            ..world.meshes[0].clone()
        };
        // The actor has a checked backing while the native catalogue is built.
        // The RTGI reader below sees only the scene and static assets: trying
        // to open the actor's rest triangles would still fail.
        actor.validate().unwrap();
        let package = NativeAuthoring::read(&fixture).unwrap().unwrap();
        let mut author = NativeAuthoring::new(package.id.clone(), Some(package)).unwrap();
        world.record_bases.push(
            author
                .base(
                    &actor.id,
                    None,
                    AuthoredGeometry::Mesh(actor.key.clone()),
                    AuthoredMaterial::default(),
                )
                .unwrap(),
        );
        world.meshes.push(actor.clone());
        let backing = tempfile::tempdir().unwrap();
        let payload = backing.path().join(&actor.key);
        fs::create_dir_all(payload.parent().unwrap()).unwrap();
        fs::write(payload, vec![0; actor.byte_len().unwrap() as usize]).unwrap();
        let assets = Vfs::new(vec![
            Mount::loose(&fixture).unwrap(),
            Mount::loose(backing.path()).unwrap(),
        ]);
        let native =
            crate::test_content::from_document(&assets, Arc::new(world), &author.into_document());
        let index = SceneIndex::new(native);
        let space = index.space("wall").unwrap();
        let mut raster = SpaceScene::from_bytes(&original.read(&space.scene).unwrap()).unwrap();
        let baseline = load(&original, &index.0, &index.2, space, Settings::default()).unwrap();
        let pose = Pose {
            translation: [24., 4., 8.5],
            rotation: Quat::from_rotation_y(0.6).to_array(),
        };
        raster.placements.push(Placement {
            id: actor.id.clone(),
            base: actor.id.clone(),
            pose,
            marker: None,
            origin: None,
        });
        let overlay = tempfile::tempdir().unwrap();
        let room_path = overlay.path().join(&space.scene);
        fs::create_dir_all(room_path.parent().unwrap()).unwrap();
        fs::write(&room_path, serde_json::to_vec(&raster).unwrap()).unwrap();
        fs::write(
            overlay.path().join(WORLD_INDEX_KEY),
            serde_json::to_vec(index.0.header().as_ref()).unwrap(),
        )
        .unwrap();
        let loose = Vfs::new(vec![
            Mount::loose(&fixture).unwrap(),
            Mount::loose(overlay.path()).unwrap(),
        ]);
        let pack = tempfile::tempdir().unwrap();
        mundus_vfs::publish(&loose, pack.path()).unwrap();
        let packed = Vfs::new(vec![Mount::packed(pack.path()).unwrap()]);
        for vfs in [&loose, &packed] {
            assert_eq!(
                WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap())
                    .unwrap()
                    .meshes,
                index.0.meshes
            );
        }

        let local = actor.local_bounds_at(pose).unwrap();
        assert!(local.min[0] < actor.bounds.min[0] && local.max[0] > actor.bounds.max[0]);
        let rotation = Quat::from_array(pose.rotation).normalize();
        let translation = Vec3::from_array(pose.translation);
        let corners = [local.min[0], local.max[0]].into_iter().flat_map(|x| {
            [local.min[1], local.max[1]].into_iter().flat_map(move |y| {
                [local.min[2], local.max[2]]
                    .into_iter()
                    .map(move |z| translation + rotation * Vec3::new(x, y, z))
            })
        });
        let mut expected = Vec::new();
        let (min, max) = corners.fold(
            (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
            |(min, max), corner| (min.min(corner), max.max(corner)),
        );
        write_floats(&mut expected, min.extend(0.).to_array());
        write_floats(&mut expected, max.extend(0.).to_array());

        let read =
            |vfs, budget| read_mounted_skin_test_scene(vfs, space, &index.0, &index.2, budget);
        let budget = EnvironmentBudget::new(1 << 20);
        let loose_source = read(&loose, &budget).unwrap();
        let packed_source = read(&packed, &budget).unwrap();
        let insufficient = EnvironmentBudget::new(1);
        assert!(read(&loose, &insufficient).is_none());
        // A replacement on disk must not change a previously admitted room.
        raster.placements.last_mut().unwrap().pose.translation[0] -= 4.;
        fs::write(&room_path, serde_json::to_vec(&raster).unwrap()).unwrap();
        assert_ne!(
            read(&loose, &budget)
                .unwrap()
                .placements
                .last()
                .unwrap()
                .pose,
            pose
        );
        for (vfs, source) in [(&loose, loose_source), (&packed, packed_source)] {
            let run =
                |settings| mounted_skin(vfs, &index.0, &index.2, space, settings, &source, None);
            assert!(
                run(Settings {
                    scene_read_bytes: source.scene_bytes - 1,
                    ..Default::default()
                })
                .is_err()
            );
            let room = run(Settings::default()).unwrap();
            assert_eq!(room.unknown, expected);
            assert_eq!(room.materials, baseline.materials);
            assert_eq!(room.normals, baseline.normals);
            assert_eq!(room.instances.len(), baseline.instances.len());
            for (actual, before) in room.instances.iter().zip(&baseline.instances) {
                assert_eq!(actual.transform, before.transform);
                assert_eq!(
                    room.products[actual.product].vertices,
                    baseline.products[before.product].vertices
                );
            }
        }
    }

    #[test]
    fn mask_and_opaque_instances_sharing_a_mesh_keep_distinct_blas_flags_and_one_uv_table() {
        use mundus_world::{BaseAlpha, WORLD_INDEX_KEY};
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let vfs = Vfs::new(vec![Mount::loose(&path).unwrap()]);
        let mut world = WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let package = crate::test_content::portal_document();
        let mut author = NativeAuthoring::new(package.id.clone(), Some(package)).unwrap();
        world.record_bases.push(
            author
                .base(
                    "masked-sculpture",
                    None,
                    AuthoredGeometry::Mesh("world/portal-lab/meshes/sculpture.mesh".into()),
                    AuthoredMaterial {
                        color: [0.8, 0.6, 0.4],
                        alpha: BaseAlpha::Mask { cutoff: 0.4 },
                        base_color_texture: Some("mundus.base:0x20".parse().unwrap()),
                        ..default()
                    },
                )
                .unwrap(),
        );
        let native =
            crate::test_content::from_document(&vfs, Arc::new(world), &author.into_document());
        let index = SceneIndex::new(native);
        let space = index.space("observatory").unwrap();
        let mut raster = SpaceScene::from_bytes(&vfs.read(&space.scene).unwrap()).unwrap();
        let mut placement = raster
            .placements
            .iter()
            .find(|p| p.base == "sculpture")
            .unwrap()
            .clone();
        placement.id = "masked-sculpture-instance".into();
        placement.base = "masked-sculpture".into();
        raster.placements.push(placement);
        index.0.check_scene(space, &raster).unwrap();
        let selection =
            super::super::albedo::Selection::resolve(&index, "masked-sculpture").unwrap();
        let mesh = selection.mesh;
        let run = |material| {
            assemble(
                &vfs,
                &index.0,
                &index.2,
                space,
                Settings::default(),
                Read {
                    meshes: MeshCoverage::Cooked,
                    skin_pose: None,
                    material,
                    placements: &mounted(raster.placements.clone(), &index.2),
                    sun: raster.sun,
                    bytes: 0,
                    start: Instant::now(),
                },
                None,
            )
        };
        assert!(run(None).is_err());
        assert!(run(Some(HitMaterial::UnknownOpacity(selection.base))).is_err());
        let room = run(Some(HitMaterial::Textured(selection))).unwrap();
        let plain = room
            .products
            .iter()
            .find(|g| g.key == Product::Mesh(mesh))
            .unwrap();
        let masked = room
            .products
            .iter()
            .find(|g| g.key == Product::MaskedMesh(mesh))
            .unwrap();
        assert_eq!(plain.vertices, masked.vertices);
        assert_eq!(room.corners.len(), masked.vertices.len() / 12 * 24);
        let asset = &index.0.meshes[mesh];
        let source = vfs
            .read_range_exact_measured(
                &asset.key,
                asset.range(0).unwrap(),
                asset.byte_len().unwrap(),
            )
            .unwrap();
        let lod = asset.decode_lod(0, &source.bytes).unwrap();
        for (&vertex, corner) in lod.indices.iter().zip(room.corners.chunks_exact(24)) {
            let v = lod.vertices[vertex as usize];
            let actual: [f32; 6] = std::array::from_fn(|i| {
                f32::from_le_bytes(corner[4 * i..4 * i + 4].try_into().unwrap())
            });
            assert_eq!(
                actual,
                [v.uv[0], v.uv[1], v.normal[0], v.normal[1], v.normal[2], 0.]
            );
        }
        let faces = u32::try_from(masked.vertices.len() / 36).unwrap();
        assert!(
            plain.first_face + faces <= masked.first_face
                || masked.first_face + faces <= plain.first_face
        );
        assert_eq!(room.materials.len(), room.instances.len() * 32);
        for (geometry, kind, cutoff) in [(plain, 1, 0.0), (masked, 5, 0.4)] {
            // The TLAS custom index is the instance ordinal. A room may append
            // portal slabs after the authored placements.
            let mut surfaces = room
                .instances
                .iter()
                .zip(room.materials.chunks_exact(32))
                .filter_map(|(instance, surface)| {
                    (room.products[instance.product].key == geometry.key).then_some(surface)
                })
                .peekable();
            assert!(surfaces.peek().is_some());
            for surface in surfaces {
                assert_eq!(
                    u32::from_le_bytes(surface[12..16].try_into().unwrap()),
                    kind
                );
                assert_eq!(
                    u32::from_le_bytes(surface[16..20].try_into().unwrap()),
                    geometry.first_face
                );
                assert_eq!(
                    f32::from_le_bytes(surface[20..24].try_into().unwrap()),
                    cutoff
                );
            }
        }
    }

    #[test]
    fn mounted_geometry_preserves_placement_transform_and_cooked_triangles() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let vfs = Vfs::new(vec![Mount::loose(&path).unwrap()]);
        let header = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
        let index = SceneIndex::new(crate::test_content::world(&vfs, header));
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
        // The exact plain input scratch fits, but a simultaneously live
        // selected corner table does not. Reject before any VFS payload I/O.
        let slot = index.2.meshes["sculpture"];
        let range = mesh.range(0).unwrap();
        let read_bound = Vfs::range_read_bound(range, mesh.byte_len().unwrap()).unwrap();
        let mut selected = Builder {
            material: Some(super::super::albedo::Selection {
                mesh: slot,
                base: 0,
                texture: 0,
                textures: crate::stream::material_textures::MaterialTextures::new([
                    Some(0),
                    None,
                    None,
                ]),
                color: [1.; 3],
                alpha: mundus_world::BaseAlpha::Opaque {},
            }),
            vfs: &vfs,
            world: &index.0,
            remaining: read_bound * 3 + u64::from(mesh.lods[0].indices) * 18,
            keys: HashMap::new(),
            payload_read: 0,
            room,
        };
        assert!(
            selected
                .add(Product::Mesh(slot), index.0.spawn.pose, [1.; 3], 4)
                .is_err()
        );
        assert_eq!(selected.payload_read, 0);
        assert!(selected.room.corners.is_empty());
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
