//! GPU-displaced patches for hosts that publish bounded, independently resident
//! refinement cuts. The shared mesh defines connectivity; a private immutable
//! image owns the source samples for one revision of one patch.
use crate::mesh::build_streamed_patch;
use bevy::{
    asset::{AssetPath, RenderAssetUsages, embedded_asset, embedded_path},
    camera::primitives::Aabb,
    image::ImageSampler,
    material::OpaqueRendererMethod,
    mesh::MeshVertexBufferLayoutRef,
    pbr::{ExtendedMaterial, MaterialExtension, MaterialExtensionKey, MaterialExtensionPipeline},
    prelude::*,
    render::render_resource::{
        AsBindGroup, Extent3d, RenderPipelineDescriptor, SpecializedMeshPipelineError,
        TextureDimension, TextureFormat,
    },
    shader::{ShaderRef, load_shader_library},
};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

#[cfg(feature = "grass")]
use bevy::{
    asset::uuid_handle,
    render::{render_resource::encase::StorageBuffer, storage::ShaderBuffer},
};
#[cfg(feature = "grass")]
use bevy_grass::{FarGrass, GrassSettings, GrassStyle, GrassWindFrame, GrassWindSystems};

#[cfg(feature = "grass")]
const FAR_GRASS_BUFFER: Handle<ShaderBuffer> = uuid_handle!("b1dbacb9-29c8-4687-8639-4fc556a8599b");

pub struct StreamedTerrainPlugin;

impl Plugin for StreamedTerrainPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "terrain.wesl");
        load_shader_library!(app, "fog_functions.wesl");
        load_shader_library!(app, "sun_shadow.wesl");
        app.init_resource::<PatchMeshes>()
            .add_plugins(MaterialPlugin::<SurfaceMaterial>::default());
        #[cfg(feature = "grass")]
        app.add_systems(Update, sync_far_grass.after(GrassWindSystems::Sample));
    }
}

pub type SurfaceMaterial = ExtendedMaterial<StandardMaterial, StreamedSurface>;

#[derive(Asset, AsBindGroup, Reflect, Debug, Clone)]
pub struct StreamedSurface {
    #[texture(104, sample_type = "u_int", visibility(vertex))]
    pub samples: Handle<Image>,
    #[cfg(feature = "grass")]
    #[storage(105, read_only, visibility(fragment))]
    far: Handle<ShaderBuffer>,
    #[cfg(feature = "grass")]
    #[texture(106, visibility(fragment))]
    #[sampler(107, visibility(fragment))]
    gusts: Handle<Image>,
}

/// Update the contents of one fixed-size buffer shared by every streamed patch.
/// Bevy reuses its GPU binding whenever the buffer size and usage stay constant.
#[cfg(feature = "grass")]
fn sync_far_grass(
    wind: Res<GrassWindFrame>,
    settings: Res<GrassSettings>,
    mut buffers: ResMut<Assets<ShaderBuffer>>,
) {
    if !wind.is_changed() && !settings.is_changed() {
        return;
    }
    let uniform = FarGrass::new(&GrassStyle::MEADOW).uniform(&wind, &settings);
    let mut data = StorageBuffer::new(Vec::<u8>::new());
    data.write(&uniform)
        .expect("far grass is a fixed-size storage uniform");
    let bytes = data.into_inner();
    if let Some(mut buffer) = buffers.get_mut(&FAR_GRASS_BUFFER) {
        buffer.clear();
        buffer.extend_from_slice(&bytes);
    } else {
        let _ = buffers.insert(
            &FAR_GRASS_BUFFER,
            ShaderBuffer::new(bytes, RenderAssetUsages::default()),
        );
    }
}

fn shader() -> ShaderRef {
    AssetPath::from_path_buf(embedded_path!("terrain.wesl"))
        .with_source("embedded")
        .into()
}

impl MaterialExtension for StreamedSurface {
    fn vertex_shader() -> ShaderRef {
        shader()
    }
    fn prepass_vertex_shader() -> ShaderRef {
        shader()
    }
    fn fragment_shader() -> ShaderRef {
        shader()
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
pub struct PatchMeshes(HashMap<PatchShape, Weak<PatchMesh>>);

pub struct PatchMesh {
    pub handle: Handle<Mesh>,
    pub vertices: u32,
    pub indices: u32,
}

/// The two immutable RGBA32Uint rows needed to reconstruct the streamed
/// vertex shader's position and linear albedo using the shared patch mesh.
pub struct SurfaceSamples {
    rows: Box<[u8]>,
}
impl SurfaceSamples {
    pub fn bytes(&self) -> usize {
        self.rows.len()
    }

    pub fn vertex(&self, index: usize, ordinal: [f32; 3]) -> Option<([f32; 3], [f32; 3])> {
        let count = self.rows.len() / 32;
        let [x, _, z] = ordinal;
        if index >= count
            || !(0.0..count as f32).contains(&x)
            || !(0.0..count as f32).contains(&z)
            || x.fract() != 0.0
            || z.fract() != 0.0
        {
            return None;
        }
        let read = |texel: usize, channel: usize| {
            let offset = 16 * texel + 4 * channel;
            f32::from_le_bytes(self.rows[offset..offset + 4].try_into().unwrap())
        };
        Some((
            [read(x as usize, 0), read(index, 1), read(z as usize, 2)],
            std::array::from_fn(|channel| read(count + index, channel)),
        ))
    }
}

pub struct Page {
    shape: PatchShape,
    samples: Image,
    pub bounds: Aabb,
}

impl Page {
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
                [0, p.y.to_bits(), 0, cover],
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
        // The flat mesh stores axis ordinals. Keep the exact source coordinates,
        // including a shorter final cell and distant origin rounding, once per axis.
        // Row zero: X lookup in R, per-vertex height in G, Z lookup in B, grass in A.
        for (axis, values) in axes.iter().enumerate() {
            for (i, value) in values.iter().enumerate() {
                let at = i * 16 + axis * 8;
                data[at..at + 4].copy_from_slice(&value.to_le_bytes());
            }
        }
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

    pub fn upload(
        self,
        cache: &mut PatchMeshes,
        meshes: &mut Assets<Mesh>,
        images: &mut Assets<Image>,
        materials: &mut Assets<SurfaceMaterial>,
    ) -> (Arc<PatchMesh>, Handle<Image>, Handle<SurfaceMaterial>) {
        cache.0.retain(|_, shape| shape.strong_count() != 0);
        let geometry = cache
            .0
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
                cache.0.insert(self.shape, Arc::downgrade(&geometry));
                geometry
            });
        let samples = images.add(self.samples);
        let material = materials.add(ExtendedMaterial {
            base: StandardMaterial {
                perceptual_roughness: 0.85,
                opaque_render_method: OpaqueRendererMethod::Forward,
                ..default()
            },
            extension: StreamedSurface {
                samples: samples.clone(),
                #[cfg(feature = "grass")]
                far: FAR_GRASS_BUFFER,
                #[cfg(feature = "grass")]
                gusts: FarGrass::GUSTS,
            },
        });
        (geometry, samples, material)
    }
}
