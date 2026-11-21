pub(super) mod cards;

use super::{Buffer, clumps};
use bevy::{
    asset::RenderAssetUsages,
    camera::{
        primitives::Aabb,
        visibility::{NoAutoAabb, RenderLayers},
    },
    light::TransmittedShadowReceiver,
    mesh::MeshVertexBufferLayoutRef,
    pbr::{
        ExtendedMaterial, MaterialExtension, MaterialExtensionKey, MaterialExtensionPipeline,
        PreparedMaterial, StandardMaterialUniform,
    },
    prelude::*,
    render::{
        erased_render_asset::ErasedRenderAssets,
        material_bind_groups::MaterialBindGroupAllocators,
        mesh::{RenderMesh, allocator::MeshAllocator},
        render_asset::RenderAssets,
        render_resource::{
            AsBindGroup, PrimitiveTopology, RenderPipelineDescriptor, ShaderType,
            SpecializedMeshPipelineError,
        },
        storage::{GpuShaderBuffer, ShaderBuffer},
    },
    shader::ShaderRef,
};
use mundus_world::{Bounds, GrassPatchIndex, TerrainLayout, TerrainPage};
use std::{any::TypeId, sync::Arc};

const BLADES: usize = 8;
pub(super) const MAX_ROOTS: usize = (4 * TerrainLayout::PAGE_CELLS).pow(2) as usize;
const RECORD_BYTES: u64 = size_of::<[u32; 8]>() as u64;
const TEMPLATE_BYTES: u64 = (MAX_ROOTS * 2 - 1) as u64 * (BLADES * 3 * 40) as u64;
pub(crate) fn shared_bytes(cards: bool) -> u64 {
    if cards {
        (MAX_ROOTS * 2 - 1) as u64 * cards::SLOT_BYTES + cards::IMAGE_BYTES
    } else {
        TEMPLATE_BYTES
    }
}
fn draw_bytes(count: usize) -> u64 {
    if count == 0 {
        0
    } else {
        count as u64 * RECORD_BYTES + 16 + StandardMaterialUniform::min_size().get()
    }
}
pub(super) fn reservation() -> u64 {
    draw_bytes(MAX_ROOTS)
}

type TuftMaterial = ExtendedMaterial<StandardMaterial, TuftExtension>;
#[derive(Asset, TypePath, AsBindGroup, Clone)]
struct TuftExtension {
    #[storage(100, read_only, visibility(vertex))]
    roots: Handle<ShaderBuffer>,
    #[uniform(101)]
    geometry: Vec4,
}
impl MaterialExtension for TuftExtension {
    fn prepass_vertex_shader() -> ShaderRef {
        "embedded://bevy_pbr/prepass/prepass.wesl".into()
    }
    fn deferred_vertex_shader() -> ShaderRef {
        Self::prepass_vertex_shader()
    }
    fn specialize(
        _: &MaterialExtensionPipeline,
        d: &mut RenderPipelineDescriptor,
        _: &MeshVertexBufferLayoutRef,
        _: MaterialExtensionKey<Self>,
    ) -> Result<(), SpecializedMeshPipelineError> {
        d.vertex.shader_defs.push("MUNDUS_COMPACT_TUFT".into());
        Ok(())
    }
}

pub(crate) struct Templates {
    pub(super) mask: Option<Handle<Image>>,
    pub(super) surface_mask_fraction: Option<f32>,
    diffuse_transmission: f32,
    meshes: Vec<Buffer>,
}
impl Templates {
    pub(super) fn install(app: &mut App, style: crate::config::TerrainGrass) -> Arc<Self> {
        let cards = style.compact_tuft_cards;
        app.add_plugins(MaterialPlugin::<TuftMaterial>::default());
        let image = cards.then(cards::image);
        let surface_mask_fraction =
            image
                .as_ref()
                .filter(|_| style.surface_grass_coverage)
                .map(|image| {
                    let pixels = (cards::SIDE * cards::SIDE) as usize;
                    let rgba = image.data.as_ref().expect("initialized card mask");
                    rgba[..pixels * 4]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|p| p[3] >= 128)
                        .count() as f32
                        / pixels as f32
                });
        let mask = image.map(|image| app.world_mut().resource_mut::<Assets<Image>>().add(image));
        let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
        let meshes = (0..=MAX_ROOTS.ilog2())
            .map(|power| {
                let slots = 1 << power;
                let mesh = if cards {
                    cards::template(slots)
                } else {
                    template(slots)
                };
                Buffer::new(mesh, &mut meshes)
            })
            .collect();
        info!(target: "mundus_grass_compact", event="templates", bytes=shared_bytes(cards), cards, diffuse_transmission=style.card_diffuse_transmission, max_roots=MAX_ROOTS);
        Arc::new(Self {
            mask,
            surface_mask_fraction,
            meshes,
            diffuse_transmission: style.card_diffuse_transmission,
        })
    }
}

fn template(slots: usize) -> Mesh {
    let vertices = slots * BLADES * 3;
    let mut positions = Vec::with_capacity(vertices);
    let mut normals = Vec::with_capacity(vertices);
    let mut colors = Vec::with_capacity(vertices);
    for slot in 0..slots {
        for blade in 0..BLADES {
            // An irregular spiral within one rooted tuft. The shader scales these
            // ground offsets and erects each triangle on the sampled terrain plane.
            let axis = Vec2::from_angle(blade as f32 * 2.4 + 0.22);
            let offset = axis * (0.09 + 0.33 * (blade as f32 / 7.0).sqrt());
            for corner in 0..3 {
                positions.push([(slot * 32 + blade * 4 + corner) as f32, offset.x, offset.y]);
                normals.push([-axis.x, 0.35, -axis.y]);
                let shade = if corner == 2 {
                    0.94 + 0.02 * (blade % 4) as f32
                } else {
                    0.64
                };
                colors.push([shade, shade, shade, 1.0]);
            }
        }
    }
    Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
    .with_inserted_attribute(Mesh::ATTRIBUTE_COLOR, colors)
}

#[derive(bevy::ecs::system::SystemParam)]
pub(crate) struct UploadAssets<'w> {
    roots: ResMut<'w, Assets<ShaderBuffer>>,
    materials: ResMut<'w, Assets<TuftMaterial>>,
}

pub(super) struct Page {
    records: Vec<[u32; 8]>,
    bounds: Aabb,
    geometry: Vec4,
    templates: Arc<Templates>,
}
impl Page {
    pub(super) fn build(
        page: &TerrainPage,
        grid: clumps::Grid,
        patches: &GrassPatchIndex,
        strength: f32,
        world: Bounds,
        fade: Option<[f32; 2]>,
        templates: Arc<Templates>,
    ) -> Option<Self> {
        let [start, end] = fade.unwrap_or([0.0; 2]);
        let scale = 1.0 + 0.6 * f32::from(grid.level());
        let (records, bounds) = roots_on_surface(page, &grid, patches, strength, world, scale)?;
        Some(Self {
            records,
            bounds,
            geometry: Vec4::new(start, end, scale, 0.),
            templates,
        })
    }
    pub(super) fn bytes(&self) -> u64 {
        draw_bytes(self.records.len())
    }
    pub(super) fn count(&self) -> usize {
        self.records.len()
    }
    /// Expected opaque face area of the three crossed cards in the accepted, fitted draw.
    pub(super) fn card_areas(&self) -> impl Iterator<Item = (Vec2, f64)> + '_ {
        let opacity = self.templates.surface_mask_fraction.unwrap_or(0.);
        self.records.iter().map(move |r| {
            let [low, high, width] = [r[4], r[5], r[6]].map(f32::from_bits);
            let fit = (r[3] >> 24) as f32 / 255.;
            let span = 2. * (0.42 * self.geometry.z).min(4.3 * width) * fit;
            // Cards sample the upper 24% of the authored height interval.
            let mean_height = low + 0.88 * (high - low);
            (
                Vec2::new(f32::from_bits(r[0]), f32::from_bits(r[2])),
                3. * f64::from(span) * f64::from(mean_height) * f64::from(opacity),
            )
        })
    }
    pub(super) fn upload(self, assets: &mut UploadAssets) -> Draw {
        let count = self.records.len();
        let template = &self.templates.meshes[count.next_power_of_two().ilog2() as usize];
        let mask = self.templates.mask.clone();
        let mut geometry = self.geometry;
        geometry.w = if mask.is_some() { 1.0 } else { 0.0 };
        let roots = assets.roots.add(ShaderBuffer::new(
            self.records,
            RenderAssetUsages::RENDER_WORLD,
        ));
        let material = assets.materials.add(TuftMaterial {
            base: StandardMaterial {
                alpha_mode: if mask.is_some() {
                    AlphaMode::Mask(0.5)
                } else {
                    AlphaMode::Opaque
                },
                base_color_texture: mask.clone(),
                diffuse_transmission: self.templates.diffuse_transmission,
                cull_mode: None,
                double_sided: true,
                perceptual_roughness: 0.91,
                ..default()
            },
            extension: TuftExtension {
                roots: roots.clone(),
                geometry,
            },
        });
        Draw {
            transmitted_shadow: self.templates.diffuse_transmission > 0.0,
            template: template.mesh.clone(),
            template_vertices: template.vertices,
            roots,
            material,
            bounds: self.bounds,
            count,
        }
    }
}

// Record words match MundusRoot in the vertex shader: XYZ, packed tint/fit,
// authored height interval, blade width and the quantized terrain slope.
fn roots_on_surface(
    page: &TerrainPage,
    grid: &clumps::Grid,
    patches: &GrassPatchIndex,
    strength: f32,
    world: Bounds,
    scale: f32,
) -> Option<(Vec<[u32; 8]>, Aabb)> {
    let [min, max] = grid.rect().map(Vec2::from_array);
    let mut records = Vec::new();
    let mut lo = Vec3::splat(f32::INFINITY);
    let mut hi = Vec3::splat(f32::NEG_INFINITY);
    grid.visit(page, |root, slope, seed, material| {
        let Some((heights, width, tint, patch_min, patch_max)) = clumps::patch_sample(
            patches,
            root.xz().to_array(),
            material,
            strength,
            seed,
            |p| (p.blade_height, p.blade_width, p.color, p.min, p.max),
        ) else {
            return;
        };
        let (packed_slope, slope) = encode_slope(slope);
        let width = (width * (2.8 * scale)).min(0.32);
        let radius = 0.43 * scale + 0.5 * width + 0.42 * heights[1];
        let horizontal = (root.xz() - min.max(Vec2::from_array(patch_min)))
            .min(max.min(Vec2::from_array(patch_max)) - root.xz())
            .min_element();
        let vertical = (root.y - world.min[1]).min(world.max[1] - root.y - heights[1]);
        if vertical < 0.0 {
            return;
        }
        let rise = radius * slope.length();
        let fit_y = if rise > 0.0 { vertical / rise } else { 1.0 };
        let fit = (horizontal / radius).min(fit_y).clamp(0.0, 1.0);
        let fit_byte = (fit * 255.0).floor() as u8;
        if fit_byte == 0 {
            return;
        }
        let [r, g, b] = tint.map(|v| (v * 255.0).round() as u8);
        let tint_fit = u32::from_le_bytes([r, g, b, fit_byte]);
        let radius = radius * (f32::from(fit_byte) / 255.0);
        let delta = Vec3::new(radius, radius * slope.length(), radius);
        lo = lo.min(root - delta);
        hi = hi.max(root + delta + Vec3::Y * heights[1]);
        records.push([
            root.x.to_bits(),
            root.y.to_bits(),
            root.z.to_bits(),
            tint_fit,
            heights[0].to_bits(),
            heights[1].to_bits(),
            width.to_bits(),
            packed_slope,
        ]);
    });
    (!records.is_empty()).then(|| (records, Aabb::from_min_max(lo, hi)))
}

fn encode_slope(slope: Vec2) -> (u32, Vec2) {
    let oct = slope / (1.0 + slope.x.abs() + slope.y.abs());
    let [x, z] = oct.to_array().map(|s| (s * 32767.0).round() as i16);
    let quantized = Vec2::new(f32::from(x), f32::from(z)) / 32767.0;
    let decoded = quantized / (1.0 - quantized.x.abs() - quantized.y.abs()).max(1.0 / 32767.0);
    (u32::from(x as u16) | (u32::from(z as u16) << 16), decoded)
}

pub(super) struct Draw {
    transmitted_shadow: bool,
    template_vertices: u32,
    template: Handle<Mesh>,
    roots: Handle<ShaderBuffer>,
    material: Handle<TuftMaterial>,
    bounds: Aabb,
    count: usize,
}
impl Draw {
    pub(super) fn spawn(
        &self,
        parent: Entity,
        layers: RenderLayers,
        commands: &mut Commands,
    ) -> Entity {
        let mut child = commands.spawn((
            ChildOf(parent),
            layers,
            Transform::IDENTITY,
            Mesh3d(self.template.clone()),
            MeshMaterial3d(self.material.clone()),
            NoAutoAabb,
            self.bounds,
        ));
        if self.transmitted_shadow {
            child.insert(TransmittedShadowReceiver);
        }
        child.id()
    }
    pub(super) fn ids(&self) -> Ids {
        Ids {
            roots: self.roots.id(),
            material: self.material.id(),
            template: self.template.id(),
            count: self.count,
        }
    }
    pub(super) fn ready(
        &self,
        gpu: &Gpu,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> Result<bool, String> {
        let Some(roots) = gpu.roots.get(self.roots.id()) else {
            return Ok(false);
        };
        if !roots.had_data || roots.buffer.size() != self.count as u64 * RECORD_BYTES {
            return Err("compact grass storage size mismatch".into());
        }
        let template_id = self.template.id();
        let Some(template) = meshes.get(template_id) else {
            return Ok(false);
        };
        if template.vertex_count != self.template_vertices {
            return Err("compact grass template size mismatch".into());
        }
        let group = gpu
            .materials
            .get(self.material.id().untyped())
            .and_then(|m| {
                gpu.allocators
                    .get(&TypeId::of::<TuftMaterial>())?
                    .get(m.binding.group)
            });
        Ok(group.is_some_and(|slab| slab.bind_group().is_some())
            && allocator
                .mesh_vertex_slice(&template_id)
                .is_some_and(|v| v.range.len() >= self.template_vertices as usize))
    }
}

#[derive(bevy::ecs::system::SystemParam)]
pub(crate) struct Gpu<'w> {
    pub roots: Res<'w, RenderAssets<GpuShaderBuffer>>,
    pub materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    pub allocators: Res<'w, MaterialBindGroupAllocators>,
}
pub(super) struct Ids {
    roots: AssetId<ShaderBuffer>,
    material: AssetId<TuftMaterial>,
    template: AssetId<Mesh>,
    count: usize,
}
impl Ids {
    pub(super) fn note(&self, event: &'static str, surface: AssetId<Mesh>) {
        use crate::geometry::handle_text;
        debug!(target: "mundus_grass_compact", event, surface=%handle_text(surface), roots_handle=%handle_text(self.roots), material_handle=%handle_text(self.material), template_handle=%handle_text(self.template), roots=self.count, storage_bytes=self.count as u64 * RECORD_BYTES, draw_bytes=draw_bytes(self.count));
    }
    pub(super) fn released(&self, gpu: &Gpu) -> bool {
        gpu.roots.get(self.roots).is_none() && gpu.materials.get(self.material.untyped()).is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_world::{GrassPatch, Terrain, TerrainLod, TerrainSample};

    #[test]
    fn accepted_card_area_uses_the_fitted_span_height_and_current_mask() {
        let record = |x: f32, fit: u8| {
            [
                x.to_bits(),
                0,
                4f32.to_bits(),
                u32::from(fit) << 24,
                1f32.to_bits(),
                2f32.to_bits(),
                0.25f32.to_bits(),
                0,
            ]
        };
        let page = Page {
            records: vec![record(5., 255), record(13., 128)],
            bounds: Aabb::from_min_max(Vec3::ZERO, Vec3::splat(16.)),
            geometry: Vec4::new(0., 0., 1., 0.),
            templates: Arc::new(Templates {
                mask: Some(Handle::default()),
                surface_mask_fraction: Some(0.4),
                diffuse_transmission: 0.2,
                meshes: vec![],
            }),
        };
        let a: Vec<_> = page.card_areas().collect();
        assert_eq!(a[0].0, Vec2::new(5., 4.));
        assert!((a[0].1 - 3. * 0.84 * 1.88 * 0.4).abs() < 1e-6);
        assert!((a[1].1 / a[0].1 - 128. / 255.).abs() < 1e-6);
    }

    #[test]
    fn surface_uv_reservations_include_actual_vertices_at_each_owner() {
        use crate::terrain::{PageData, PageSource};
        use mundus_world::TerrainTile;
        let layout = TerrainLayout {
            origin: [0.; 2],
            spacing: 4.,
            dimensions: [36, 39],
        };
        let bounds = Bounds {
            min: [0.; 3],
            max: [160.; 3],
        };
        let source = |fraction: Option<f32>| {
            let mut source = PageSource::new(layout, PageData::Cooked, vec![], bounds);
            source.enable_grass_geometry(Some(Arc::new(Templates {
                mask: Some(Handle::default()),
                diffuse_transmission: 0.2,
                surface_mask_fraction: fraction,
                meshes: vec![],
            })));
            source
        };
        let (off, mut on) = (source(None), source(Some(0.5)));
        let mut extra = 0u128;
        for coord in layout.pages() {
            let cost = |source: &PageSource, lod| match lod {
                TerrainLod::Coarse => source.coarse_cost(coord),
                TerrainLod::Fine => source.fine_cost(coord, 0),
            };
            for lod in [TerrainLod::Coarse, TerrainLod::Fine] {
                let before = cost(&off, lod);
                let after = cost(&on, lod);
                let bytes = before.logical / 18 * 8;
                assert_eq!(after.gpu - before.gpu, bytes);
                assert_eq!(after.read, before.read);
                if lod == TerrainLod::Coarse {
                    extra += u128::from(bytes);
                }
            }
        }
        assert_eq!(on.full_coarse_gpu - off.full_coarse_gpu, extra);
        let tile = TerrainTile {
            level: 1,
            coord: [0, 0],
        };
        let (a, b) = (
            off.overview_cost(tile).unwrap(),
            on.overview_cost(tile).unwrap(),
        );
        assert_eq!(b.gpu - a.gpu, a.logical / 18 * 8);

        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let mesh = Handle::default();
        on.enable_blade_fade([52., 112.], 56.);
        on.replace_surface(entity, &mesh, TerrainLod::Fine, &mut world.commands());
        world.flush();
        assert_eq!(
            world.get::<bevy::mesh::MeshTag>(entity).unwrap().value,
            56f32.to_bits()
        );
        on.replace_surface(entity, &mesh, TerrainLod::Coarse, &mut world.commands());
        world.flush();
        assert!(world.get::<bevy::mesh::MeshTag>(entity).is_none());
    }

    #[test]
    fn upload_inserts_roots_and_dependent_material_in_the_same_update() {
        let mut world = World::new();
        world.init_resource::<Assets<ShaderBuffer>>();
        world.init_resource::<Assets<TuftMaterial>>();
        let mut meshes = Assets::<Mesh>::default();
        let page = Page {
            records: vec![[0; 8]],
            bounds: Aabb::from_min_max(Vec3::ZERO, Vec3::ONE),
            geometry: Vec4::ZERO,
            templates: Arc::new(Templates {
                surface_mask_fraction: None,
                mask: Some(Handle::default()),
                diffuse_transmission: 0.2,
                meshes: vec![Buffer::new(cards::template(1), &mut meshes)],
            }),
        };
        let mut state = bevy::ecs::system::SystemState::<UploadAssets>::new(&mut world);
        let mut assets = state.get_mut(&mut world).unwrap();
        let draw = page.upload(&mut assets);
        assert!(assets.roots.contains(&draw.roots));
        let material = assets.materials.get(&draw.material).unwrap();
        assert_eq!(material.extension.roots, draw.roots);
        assert_eq!(material.base.diffuse_transmission, 0.2);
        assert_eq!(material.base.alpha_mode, AlphaMode::Mask(0.5));
        assert!(draw.transmitted_shadow);
    }

    #[test]
    fn packed_roots_follow_current_triangle_mask_fit_and_reservation() {
        let mut terrain = Terrain {
            origin: [0.; 2],
            spacing: 4.,
            dimensions: [17; 2],
            samples: vec![
                TerrainSample {
                    height: 0.,
                    material: 1
                };
                17 * 17
            ],
        };
        let layout = TerrainLayout::from(&terrain);
        let patch = GrassPatch {
            id: "grass".into(),
            min: [0.; 2],
            max: [64.; 2],
            density: 1e8,
            seed: 7,
            blade_height: [0.24, 0.67],
            blade_width: 0.035,
            color: [0.23, 0.51, 0.115],
            terrain_materials: vec![1],
        };
        let world = Bounds {
            min: [0., 0., 0.],
            max: [64., 20., 64.],
        };
        let grid = clumps::Grid::new(layout, [[0; 2], [16; 2]], [[0.; 2], [64.; 2]], 0, true);
        let collect = |terrain: &Terrain, patch: GrassPatch| {
            let page = layout
                .build_page(terrain, [0; 2], TerrainLod::Fine)
                .unwrap();
            roots_on_surface(
                &page,
                &grid,
                &GrassPatchIndex::new(vec![patch]),
                1.,
                world,
                1.,
            )
        };
        let (flat, bounds) = collect(&terrain, patch.clone()).unwrap();
        assert_eq!(flat.len(), 4096);
        assert_eq!(draw_bytes(flat.len()), reservation());
        let actual = ShaderBuffer::new(flat.clone(), RenderAssetUsages::RENDER_WORLD);
        assert_eq!(
            actual.cast_slice::<u32>().unwrap().len() * 4,
            flat.len() * 32
        );
        assert!(Vec3::from(bounds.min()).cmpge(Vec3::ZERO - 1e-5).all());
        assert!(
            Vec3::from(bounds.max())
                .cmple(Vec3::from_array(world.max) + 1e-5)
                .all()
        );
        let narrow = GrassPatch {
            min: [12., 7.],
            max: [47., 53.],
            ..patch.clone()
        };
        for (i, sample) in terrain.samples.iter_mut().enumerate() {
            let x = (i % 17) as f32 * 4.;
            sample.height = 2. + 0.125 * x;
            sample.material = if x >= 32. { 2 } else { 1 };
        }
        let (sloped, bounds) = collect(&terrain, narrow.clone()).unwrap();
        let (again, _) = collect(&terrain, narrow.clone()).unwrap();
        assert_eq!(sloped, again);
        assert!(sloped.len() < flat.len());
        for root in sloped {
            let [x, y, z] = [root[0], root[1], root[2]].map(f32::from_bits);
            assert_eq!(terrain.surface_at([x, z]).unwrap().material, 1);
            assert!((y - (2. + x * 0.125)).abs() < 1e-4);
            assert_eq!(u32::to_le_bytes(root[3])[..3], [59, 130, 29]);
            assert_eq!([root[4], root[5]].map(f32::from_bits), narrow.blade_height);
        }
        assert!(bounds.min().x >= narrow.min[0] - 1e-4 && bounds.max().z <= narrow.max[1] + 1e-4);
        terrain.samples.iter_mut().for_each(|s| s.material = 2);
        assert!(collect(&terrain, patch).is_none());
    }

    #[test]
    fn shared_templates_address_local_slots_and_owner_swaps_replace_the_child() {
        let mut total = 0;
        for power in 0..=MAX_ROOTS.ilog2() {
            let slots = 1usize << power;
            let mesh = template(slots);
            let positions = mesh
                .attribute(Mesh::ATTRIBUTE_POSITION)
                .unwrap()
                .as_float3()
                .unwrap();
            assert_eq!(positions.len(), slots * BLADES * 3);
            assert_eq!(positions.last().unwrap()[0] as usize / 32, slots - 1);
            total += positions.len() as u64 * 40;
        }
        assert_eq!(total, TEMPLATE_BYTES);
        let mut meshes = Assets::<Mesh>::default();
        let mut owner = Buffer::new(template(1), &mut meshes);
        owner.compact = Some(Box::new(Draw {
            roots: Handle::default(),
            material: Handle::default(),
            transmitted_shadow: true,
            template_vertices: 24,
            template: meshes.add(template(1)),
            bounds: Aabb::from_min_max(Vec3::ZERO, Vec3::ONE),
            count: 1,
        }));
        let mut world = World::new();
        let parent = world.spawn(Visibility::Hidden).id();
        let layers = RenderLayers::layer(3);
        let mut child = None;
        owner.bind_compact(&mut child, parent, layers.clone(), &mut world.commands());
        world.flush();
        let first = child.unwrap();
        assert_eq!(world.get::<ChildOf>(first).unwrap().parent(), parent);
        assert_eq!(world.get::<RenderLayers>(first), Some(&layers));
        assert!(world.get::<NoAutoAabb>(first).is_some());
        assert!(world.get::<TransmittedShadowReceiver>(first).is_some());
        assert_eq!(world.get::<Aabb>(first).unwrap().max(), Vec3::ONE.into());
        owner.compact.as_mut().unwrap().transmitted_shadow = false;
        owner.bind_compact(&mut child, parent, layers.clone(), &mut world.commands());
        world.flush();
        assert!(world.get_entity(first).is_err());
        let second = child.unwrap();
        assert!(world.get::<TransmittedShadowReceiver>(second).is_none());
        owner.compact = None;
        owner.bind_compact(&mut child, parent, layers, &mut world.commands());
        world.flush();
        assert!(child.is_none() && world.get_entity(second).is_err());
    }
}
