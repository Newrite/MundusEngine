//! GPU-displaced patches for hosts that publish bounded, independently resident
//! refinement cuts. The shared mesh defines connectivity; a private immutable
//! image owns the source samples for one revision of one patch.
use crate::mesh::build_streamed_patch;
use bevy::{
    asset::{AssetEvent, AssetId, AssetPath, AssetServer, RenderAssetUsages, embedded_asset, embedded_path},
    camera::primitives::Aabb,
    image::ImageSampler,
    material::OpaqueRendererMethod,
    mesh::MeshVertexBufferLayoutRef,
    pbr::{
        ExtendedMaterial, MaterialExtension, MaterialExtensionKey, MaterialExtensionPipeline,
        PlanarSurfaceSource,
    },
    prelude::*,
    render::render_resource::{
        AsBindGroup, Extent3d, RenderPipelineDescriptor, SpecializedMeshPipelineError,
        TextureDimension, TextureFormat,
    },
    shader::{Shader, ShaderRef},
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(feature = "grass")]
use bevy::{
    asset::uuid_handle,
    render::{
        Render, RenderApp, RenderSystems,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        render_asset::RenderAssets,
        render_resource::{BufferId, ShaderType, encase::StorageBuffer},
        renderer::RenderQueue,
        storage::{GpuShaderBuffer, ShaderBuffer},
    },
};
#[cfg(feature = "grass")]
use bevy_grass::{
    FarGrass, FarGrassUniform, GrassSettings, GrassStyle, GrassWindFrame, GrassWindSystems,
};

#[cfg(feature = "grass")]
const FAR_GRASS_BUFFER: Handle<ShaderBuffer> = uuid_handle!("b1dbacb9-29c8-4687-8639-4fc556a8599b");

pub struct StreamedTerrainPlugin;

impl StreamedTerrainPlugin {
    /// Track ownership of immutable pages for the optional planar shadow proof.
    /// Install before the first streamed terrain upload.
    pub fn enable_planar_bounds(app: &mut App) {
        let mut meshes = app.world_mut().resource_mut::<PatchMeshes>();
        if meshes.planar.is_none() {
            meshes.planar = Some(PlanarRevisions::default());
            app.add_systems(Last, revoke_planar_revisions);
        }
    }
}

impl Plugin for StreamedTerrainPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "terrain.wesl");
        crate::load_terrain_shader_libraries(app);
        app.init_resource::<PatchMeshes>()
            .add_plugins(MaterialPlugin::<SurfaceMaterial>::default());
        #[cfg(feature = "grass")]
        {
            app.add_systems(Startup, init_far_grass)
                .add_systems(Update, sample_far_grass.after(GrassWindSystems::Sample));
            if app.get_sub_app(RenderApp).is_some() {
                app.add_plugins(ExtractResourcePlugin::<FarGrassFrame>::default())
                    .sub_app_mut(RenderApp)
                    .add_systems(
                        Render,
                        upload_far_grass.in_set(RenderSystems::PrepareResources),
                    );
            }
        }
    }
}

pub type SurfaceMaterial = ExtendedMaterial<StandardMaterial, StreamedSurface>;

#[derive(Asset, AsBindGroup, Reflect, Debug, Clone)]
pub struct StreamedSurface {
    #[texture(104, sample_type = "u_int", visibility(vertex))]
    pub samples: Handle<Image>,
    #[reflect(ignore)]
    planar: Option<Arc<PlanarSurfaceSource>>,
    #[cfg(feature = "grass")]
    #[storage(105, read_only, visibility(fragment))]
    far: Handle<ShaderBuffer>,
    #[cfg(feature = "grass")]
    #[texture(106, visibility(fragment))]
    #[sampler(107, visibility(fragment))]
    gusts: Handle<Image>,
}

impl StreamedSurface {
    /// The shader used by the streamed surface, for a host replay of its prepared draw.
    pub fn render_shader(app: &App) -> Handle<Shader> {
        app.world().resource::<AssetServer>().load(shader_path())
    }

    /// Inspect a vertex from the image actually bound to this surface.
    /// CPU bytes are retained only when the page requests inspection.
    pub fn vertex_sample(&self, images: &Assets<Image>, index: usize) -> Option<Sample> {
        let image = images.get(&self.samples)?;
        let size = image.texture_descriptor.size;
        let width = size.width as usize;
        if size.height != 3
            || size.depth_or_array_layers != 1
            || image.texture_descriptor.format != TextureFormat::Rgba32Uint
            || index >= width
        {
            return None;
        }
        let bytes = image.data.as_deref()?;
        let row = |r: usize| {
            let texel = (r * width + index) * 16;
            let pixels = bytes.get(texel..texel + 16)?;
            Some(std::array::from_fn::<_, 4, _>(|channel| {
                let offset = channel * 4;
                u32::from_le_bytes(pixels[offset..offset + 4].try_into().unwrap())
            }))
        };
        let [x, y, z, cover] = row(0)?;
        let [nx, ny, nz, _] = row(1)?;
        let [r, g, b, _] = row(2)?;
        Some(Sample {
            position: [x, y, z].map(f32::from_bits),
            normal: [nx, ny, nz].map(f32::from_bits),
            albedo: [r, g, b].map(f32::from_bits),
            far_cover: cover.to_le_bytes().map(|value| f32::from(value) / 255.0),
        })
    }
}

#[cfg(feature = "grass")]
#[derive(Resource, ExtractResource, Clone, Copy, PartialEq)]
#[extract_app(RenderApp)]
struct FarGrassFrame(FarGrassUniform);

#[cfg(feature = "grass")]
fn init_far_grass(
    mut commands: Commands,
    wind: Res<GrassWindFrame>,
    settings: Res<GrassSettings>,
    mut buffers: ResMut<Assets<ShaderBuffer>>,
) {
    let mut buffer = ShaderBuffer::with_size(
        FarGrassUniform::min_size().get(),
        RenderAssetUsages::default(),
    );
    buffer.label = "streamed terrain far grass".into();
    buffers
        .insert(&FAR_GRASS_BUFFER, buffer)
        .expect("fixed far grass buffer asset");
    let uniform = FarGrass::new(&GrassStyle::MEADOW).uniform(&wind, &settings);
    commands.insert_resource(FarGrassFrame(uniform));
}

#[cfg(feature = "grass")]
fn sample_far_grass(
    wind: Res<GrassWindFrame>,
    settings: Res<GrassSettings>,
    mut frame: ResMut<FarGrassFrame>,
) {
    if wind.is_changed() || settings.is_changed() {
        let uniform = FarGrass::new(&GrassStyle::MEADOW).uniform(&wind, &settings);
        frame.set_if_neq(FarGrassFrame(uniform));
    }
}

/// Wind and fade are frame data. Keep the terrain's shader buffer asset and
/// binding stable while the current bytes advance on the render queue.
#[cfg(feature = "grass")]
fn upload_far_grass(
    frame: Option<Res<FarGrassFrame>>,
    buffers: Res<RenderAssets<GpuShaderBuffer>>,
    queue: Res<RenderQueue>,
    mut previous: Local<Option<(BufferId, FarGrassFrame)>>,
    mut bytes: Local<Vec<u8>>,
) {
    let Some((frame, gpu)) = frame.zip(buffers.get(FAR_GRASS_BUFFER.id())) else {
        return;
    };
    let current = (gpu.buffer.id(), *frame);
    if *previous == Some(current) {
        return;
    }
    let mut storage = StorageBuffer::new(std::mem::take(&mut *bytes));
    storage
        .write(&frame.0)
        .expect("fixed far grass payload fits the storage buffer");
    *bytes = storage.into_inner();
    queue.write_buffer(&gpu.buffer, 0, &bytes);
    *previous = Some(current);
}

fn shader_path() -> AssetPath<'static> {
    AssetPath::from_path_buf(embedded_path!("terrain.wesl")).with_source("embedded")
}

impl MaterialExtension for StreamedSurface {
    fn planar_surface_source(&self) -> Option<Arc<PlanarSurfaceSource>> {
        self.planar.clone()
    }

    fn vertex_shader() -> ShaderRef {
        shader_path().into()
    }
    fn prepass_vertex_shader() -> ShaderRef {
        shader_path().into()
    }
    fn fragment_shader() -> ShaderRef {
        shader_path().into()
    }

    fn specialize(
        _: &MaterialExtensionPipeline,
        desc: &mut RenderPipelineDescriptor,
        _: &MeshVertexBufferLayoutRef,
        _: MaterialExtensionKey<Self>,
    ) -> Result<(), SpecializedMeshPipelineError> {
        let enabled = |name: &str| {
            desc.vertex
                .shader_defs
                .iter()
                .any(|d| matches!(d, bevy::shader::ShaderDefVal::Bool(n, true) if n == name))
        };
        let prepass = enabled("PREPASS_PIPELINE");
        let shades = !prepass || enabled("DEFERRED_PREPASS");
        let contact_shadows = !prepass && enabled("CONTACT_SHADOWS") && enabled("DEPTH_PREPASS");
        for defs in std::iter::once(&mut desc.vertex.shader_defs)
            .chain(desc.fragment.iter_mut().map(|f| &mut f.shader_defs))
        {
            defs.push("WILDERNESS_STREAMED".into());
            #[cfg(feature = "grass")]
            defs.push("WILDERNESS_GRASS".into());
            if shades {
                defs.push("WILDERNESS_SHADE".into());
            }
            if !prepass {
                defs.push("MATERIAL_HANDLES_SSAO".into());
            }
            if contact_shadows {
                defs.push("MATERIAL_CONTACT_RECEIVER_PLANE".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub struct Sample {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub albedo: [f32; 3],
    pub far_cover: [f32; 4],
}

#[derive(Hash, Eq, PartialEq)]
struct PatchShape {
    points: Vec<[i32; 2]>,
    indices: Vec<u32>,
}

#[derive(Default, Resource)]
pub struct PatchMeshes {
    shapes: HashMap<PatchShape, Weak<PatchMesh>>,
    planar: Option<PlanarRevisions>,
}

#[derive(Default)]
struct PlanarRevisions {
    meshes: HashMap<AssetId<Mesh>, Arc<AtomicBool>>,
    samples: HashMap<AssetId<Image>, Arc<AtomicBool>>,
    materials: HashMap<AssetId<SurfaceMaterial>, Arc<AtomicBool>>,
    shader_changed: Arc<AtomicBool>,
}

fn revoke_revisions<A: Asset>(
    revisions: &mut HashMap<AssetId<A>, Arc<AtomicBool>>,
    changes: impl IntoIterator<Item = AssetEvent<A>>,
) {
    for event in changes {
        if let AssetEvent::Modified { id } | AssetEvent::Removed { id } | AssetEvent::Unused { id } =
            event
            && let Some(revision) = revisions.remove(&id)
        {
            revision.store(true, Ordering::Release);
        }
    }
}

fn revoke_planar_revisions(
    mut cache: ResMut<PatchMeshes>,
    mut meshes: MessageReader<AssetEvent<Mesh>>,
    mut samples: MessageReader<AssetEvent<Image>>,
    mut materials: MessageReader<AssetEvent<SurfaceMaterial>>,
    mut shaders: MessageReader<AssetEvent<Shader>>,
) {
    let Some(planar) = cache.planar.as_mut() else {
        return;
    };
    revoke_revisions(&mut planar.meshes, meshes.read().copied());
    revoke_revisions(&mut planar.samples, samples.read().copied());
    revoke_revisions(&mut planar.materials, materials.read().copied());
    for event in shaders.read() {
        if matches!(event, AssetEvent::Modified { .. }) {
            planar.shader_changed.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_texels_preserve_source_bits_and_grass_coverage_in_vertex_order() {
        let vertices = [
            [32_768.25, -0.0, -16.75],
            [32_768.0, 7.25, -16.75],
            [32_768.0, -3.5, -18.0],
        ]
        .map(|position| Sample {
            position,
            normal: [0., 1., 0.],
            albedo: [0.25, 0.5, 0.75],
            far_cover: [1., 0., 0.5, 0.25],
        });
        let page = Page::new(vertices, vec![0, 1, 2]).unwrap();
        let image = page.samples.data.as_ref().unwrap();
        let samples = page.surface_samples();
        for (index, vertex) in vertices.iter().enumerate() {
            let texel = &image[16 * index..16 * (index + 1)];
            assert_eq!(
                &texel[..12],
                vertex.position.map(f32::to_le_bytes).as_flattened()
            );
            assert_eq!(&texel[12..], &[255, 0, 128, 64]);
            let (position, albedo) = samples.vertex(index).unwrap();
            assert_eq!(
                position.map(f32::to_bits),
                vertex.position.map(f32::to_bits)
            );
            assert_eq!(albedo, vertex.albedo);
        }
        assert!(samples.vertex(vertices.len()).is_none());
    }

    #[test]
    fn page_revisions_follow_their_samples_and_shared_topology() {
        let mut cache = PatchMeshes {
            planar: Some(PlanarRevisions::default()),
            ..default()
        };
        let mut meshes = Assets::default();
        let mut images = Assets::default();
        let mut materials = Assets::default();
        let mut upload = |height| {
            let samples =
                [[0., height, 0.], [1., height + 1., 0.], [0., height, 1.]].map(|position| {
                    Sample {
                        position,
                        normal: [0., 1., 0.],
                        albedo: [1.; 3],
                        far_cover: [0.; 4],
                    }
                });
            let page = Page::new(samples, vec![0, 2, 1]).unwrap();
            assert_eq!(page.bounds().min().y, height);
            page.upload(&mut cache, &mut meshes, &mut images, &mut materials)
        };
        let (mesh, samples_a, material_a) = upload(2.);
        let (same_mesh, samples_b, material_b) = upload(-2.);
        assert_eq!(mesh.handle.id(), same_mesh.handle.id());
        assert!(
            materials
                .get(material_a.id())
                .unwrap()
                .extension
                .planar
                .is_some()
        );
        assert!(
            materials
                .get(material_b.id())
                .unwrap()
                .extension
                .planar
                .is_some()
        );
        let planar = cache.planar.as_mut().unwrap();
        let first = planar.materials[&material_a.id()].clone();
        let second = planar.materials[&material_b.id()].clone();
        let topology = planar.meshes[&mesh.handle.id()].clone();
        assert!(Arc::ptr_eq(&second, &planar.samples[&samples_b.id()]));
        revoke_revisions(
            &mut planar.samples,
            [AssetEvent::Modified { id: samples_a.id() }],
        );
        assert!(first.load(Ordering::Acquire));
        assert!(!second.load(Ordering::Acquire));
        assert!(!topology.load(Ordering::Acquire));
        revoke_revisions(
            &mut planar.meshes,
            [AssetEvent::Modified {
                id: mesh.handle.id(),
            }],
        );
        assert!(topology.load(Ordering::Acquire));
        assert!(planar.meshes.is_empty());
    }
}

pub struct PatchMesh {
    pub handle: Handle<Mesh>,
    pub vertices: u32,
    pub indices: u32,
}

/// The streamed image's immutable position and linear albedo rows, in vertex order.
pub struct SurfaceSamples {
    rows: Box<[u8]>,
}
impl SurfaceSamples {
    pub fn bytes(&self) -> usize {
        self.rows.len()
    }

    pub fn vertex(&self, index: usize) -> Option<([f32; 3], [f32; 3])> {
        let count = self.rows.len() / 32;
        if index >= count {
            return None;
        }
        let read = |texel: usize| {
            std::array::from_fn(|channel| {
                let offset = 16 * texel + 4 * channel;
                f32::from_le_bytes(self.rows[offset..offset + 4].try_into().unwrap())
            })
        };
        Some((read(index), read(count + index)))
    }
}

pub struct Page {
    shape: PatchShape,
    samples: Image,
    bounds: Aabb,
}

impl Page {
    /// Retain the same sample bytes in the app world for explicit diagnostics.
    pub fn retain_sample_image(&mut self) {
        self.samples.asset_usage |= RenderAssetUsages::MAIN_WORLD;
    }

    /// Per-owner charge includes the full topology even when another admitted
    /// draw currently shares it. The image holds three RGBA32Uint texels per vertex.
    pub const VERTEX_BYTES: u64 = 12 + 48;

    pub fn new(
        vertices: impl IntoIterator<Item = Sample>,
        indices: Vec<u32>,
    ) -> Result<Self, &'static str> {
        let vertices: Vec<_> = vertices.into_iter().collect();
        let count = vertices.len();
        if count == 0
            || indices.is_empty()
            || !indices.len().is_multiple_of(3)
            || indices.iter().any(|i| *i as usize >= count)
        {
            return Err("invalid streamed terrain topology");
        }
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = Vec3::splat(f32::NEG_INFINITY);
        let mut axes = [Vec::with_capacity(count), Vec::with_capacity(count)];
        let mut data = vec![0; count * 48];
        for (i, v) in vertices.iter().enumerate() {
            if !v
                .position
                .iter()
                .chain(&v.normal)
                .chain(&v.albedo)
                .chain(&v.far_cover)
                .all(|f| f.is_finite())
            {
                return Err("non-finite streamed terrain sample");
            }
            let p = Vec3::from_array(v.position);
            min = min.min(p);
            max = max.max(p);
            axes[0].push(p.x);
            axes[1].push(p.z);
            let cover = u32::from_le_bytes(
                v.far_cover
                    .map(|f| (f.clamp(0.0, 1.0) * 255.0).round() as u8),
            );
            let rows = [
                [p.x.to_bits(), p.y.to_bits(), p.z.to_bits(), cover],
                [
                    v.normal[0].to_bits(),
                    v.normal[1].to_bits(),
                    v.normal[2].to_bits(),
                    0,
                ],
                [
                    v.albedo[0].to_bits(),
                    v.albedo[1].to_bits(),
                    v.albedo[2].to_bits(),
                    0,
                ],
            ];
            for (row, words) in rows.into_iter().enumerate() {
                let start = (row * count + i) * 16;
                for (word, bytes) in words
                    .into_iter()
                    .zip(data[start..start + 16].chunks_exact_mut(4))
                {
                    bytes.copy_from_slice(&word.to_le_bytes());
                }
            }
        }
        for axis in &mut axes {
            axis.sort_unstable_by(f32::total_cmp);
            axis.dedup_by(|a, b| a.total_cmp(b).is_eq());
        }
        // Axis ordinals identify shared patch topology independently of page positions.
        let points: Vec<_> = vertices
            .iter()
            .map(|v| {
                std::array::from_fn(|i| {
                    axes[i]
                        .binary_search_by(|f| f.total_cmp(&v.position[2 * i]))
                        .expect("source coordinate") as i32
                })
            })
            .collect();
        if points
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            != points.len()
        {
            return Err("duplicate streamed terrain grid coordinate");
        }
        let bounds = Aabb::from_min_max(min, max);
        if !bounds.center.is_finite() || !bounds.half_extents.is_finite() {
            return Err("unrepresentable streamed terrain bounds");
        }
        let mut samples = Image::new(
            Extent3d {
                width: u32::try_from(count).map_err(|_| "too many terrain samples")?,
                height: 3,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            data,
            TextureFormat::Rgba32Uint,
            RenderAssetUsages::RENDER_WORLD,
        );
        samples.sampler = ImageSampler::nearest();
        Ok(Self {
            shape: PatchShape { points, indices },
            samples,
            bounds,
        })
    }

    /// Call on the page-building worker before moving the unchanged image into Bevy.
    pub fn surface_samples(&self) -> SurfaceSamples {
        let row_bytes = self.shape.points.len() * 16;
        let image = self
            .samples
            .data
            .as_deref()
            .expect("freshly built streamed surface");
        let mut rows = Vec::with_capacity(2 * row_bytes);
        rows.extend_from_slice(&image[..row_bytes]);
        rows.extend_from_slice(&image[2 * row_bytes..]);
        SurfaceSamples {
            rows: rows.into_boxed_slice(),
        }
    }

    pub fn bytes(&self) -> u64 {
        self.shape.points.len() as u64 * Self::VERTEX_BYTES + self.shape.indices.len() as u64 * 4
    }

    pub fn bounds(&self) -> Aabb {
        self.bounds
    }

    pub fn upload(
        self,
        cache: &mut PatchMeshes,
        meshes: &mut Assets<Mesh>,
        images: &mut Assets<Image>,
        materials: &mut Assets<SurfaceMaterial>,
    ) -> (Arc<PatchMesh>, Handle<Image>, Handle<SurfaceMaterial>) {
        cache.shapes.retain(|_, shape| shape.strong_count() != 0);
        let geometry = cache
            .shapes
            .get(&self.shape)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let geometry = Arc::new(PatchMesh {
                    handle: meshes.add(build_streamed_patch(
                        &self.shape.points,
                        &self.shape.indices,
                    )),
                    vertices: self.shape.points.len() as u32,
                    indices: self.shape.indices.len() as u32,
                });
                cache.shapes.insert(self.shape, Arc::downgrade(&geometry));
                if let Some(planar) = &mut cache.planar {
                    planar.meshes.insert(geometry.handle.id(), Arc::default());
                }
                geometry
            });
        let samples = images.add(self.samples);
        let material = materials.reserve_handle();
        let revision = cache.planar.as_mut().and_then(|planar| {
            let mesh_revision = planar.meshes.get(&geometry.handle.id())?.clone();
            let page_revision = Arc::new(AtomicBool::new(false));
            let source = Arc::new(PlanarSurfaceSource::new(
                self.bounds,
                geometry.handle.id(),
                material.id().untyped(),
                samples.id(),
                104,
                "WILDERNESS_STREAMED",
                [
                    mesh_revision,
                    page_revision.clone(),
                    planar.shader_changed.clone(),
                ],
            ));
            Some((source, page_revision, planar))
        });
        materials
            .insert(
                material.id(),
                ExtendedMaterial {
                    base: StandardMaterial {
                        perceptual_roughness: 0.85,
                        opaque_render_method: OpaqueRendererMethod::Forward,
                        ..default()
                    },
                    extension: StreamedSurface {
                        samples: samples.clone(),
                        planar: revision.as_ref().map(|(source, _, _)| source.clone()),
                        #[cfg(feature = "grass")]
                        far: FAR_GRASS_BUFFER,
                        #[cfg(feature = "grass")]
                        gusts: FarGrass::GUSTS,
                    },
                },
            )
            .expect("fresh streamed material handle");
        if let Some((_, page_revision, planar)) = revision {
            planar.samples.insert(samples.id(), page_revision.clone());
            planar.materials.insert(material.id(), page_revision);
        }
        (geometry, samples, material)
    }
}
