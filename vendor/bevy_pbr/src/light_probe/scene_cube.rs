//! A private scene capture can supply an environment generator only after all
//! six owned HDR faces have completed on the queue. Each request gets a new
//! source and token; an older callback cannot publish into a new request.
use bevy_app::{App, Plugin};
use bevy_asset::{AssetId, Assets, Handle, RenderAssetUsages};
use bevy_camera::{
    Camera3d, Camera3dDepthLoadOp, CameraProjection, NormalizedRenderTarget, PerspectiveProjection,
};
use bevy_core_pipeline::skybox::{SkyboxBindGroup, SkyboxPipelineId};
use bevy_core_pipeline::{
    core_3d::{AlphaMask3d, Opaque3d, main_opaque_pass_3d, main_transparent_pass_3d},
    schedule::{Core3d, Core3dSystems},
};
use bevy_ecs::prelude::*;
use bevy_image::Image;
use bevy_light::Skybox;
use bevy_math::{UVec2, Vec3, Vec4Swizzles};
use bevy_mesh::Mesh3d;
use bevy_render::diagnostic::RecordDiagnostics;
use bevy_render::{
    RenderApp,
    camera::ExtractedCamera,
    extract_component::{ExtractComponent, ExtractComponentPlugin},
    render_asset::RenderAssets,
    render_phase::ViewBinnedRenderPhases,
    render_resource::*,
    renderer::{RenderContext, RenderGraph, RenderGraphSystems, ViewQuery},
    texture::GpuImage,
    view::{ExtractedView, Msaa, RenderVisibleEntities, ViewTarget},
};
use bevy_transform::components::Transform;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

#[derive(Default)]
struct Progress {
    submitted: AtomicU8,
    complete: AtomicU8,
    filtering: AtomicBool,
    filtered: AtomicBool,
    gpu_source: Mutex<Option<TextureId>>,
}

/// Shared only by the cameras and private generator of one immutable request.
#[derive(Component, Clone)]
pub struct SceneCubeGeneration {
    source: Handle<Image>,
    progress: Arc<Progress>,
    center: Vec3,
    near: f32,
}

impl SceneCubeGeneration {
    /// Allocate an immutable source image owned by this generation. Native GGX
    /// filtering requires a power-of-two square and at least two mip levels.
    pub fn allocate(
        images: &mut Assets<Image>,
        size: u32,
        center: Vec3,
        near: f32,
    ) -> Option<Self> {
        if !center.is_finite()
            || !near.is_finite()
            || near <= 0.
            || !size.is_power_of_two()
            || !(2..=8192).contains(&size)
        {
            return None;
        }
        let mut image = Image::new_uninit(
            Extent3d {
                width: size,
                height: size,
                depth_or_array_layers: 6,
            },
            TextureDimension::D2,
            TextureFormat::Rgba16Float,
            RenderAssetUsages::all(),
        );
        image.texture_descriptor.label = Some("mundus.lighting/environment/scene_source");
        image.texture_view_descriptor = Some(TextureViewDescriptor {
            dimension: Some(TextureViewDimension::Cube),
            ..Default::default()
        });
        Some(Self::new(images.add(image), center, near))
    }

    fn new(source: Handle<Image>, center: Vec3, near: f32) -> Self {
        Self {
            source,
            center,
            near,
            progress: Arc::default(),
        }
    }

    pub fn projection(&self) -> PerspectiveProjection {
        PerspectiveProjection {
            fov: core::f32::consts::FRAC_PI_2,
            aspect_ratio: 1.,
            near: self.near,
            ..Default::default()
        }
    }

    pub fn source(&self) -> &Handle<Image> {
        &self.source
    }

    pub fn faces_complete(&self) -> u8 {
        self.progress.complete.load(Ordering::Acquire)
    }

    pub fn published(&self) -> bool {
        self.progress.filtered.load(Ordering::Acquire)
    }

    pub(super) fn filter_ready(&self, source: AssetId<Image>, gpu: TextureId) -> bool {
        self.source.id() == source
            && self.faces_complete() == 0x3f
            && !self.progress.filtering.load(Ordering::Acquire)
            && *self.progress.gpu_source.lock().unwrap() == Some(gpu)
    }

    pub(super) fn finish_filter(&self, encoder: &mut CommandEncoder) {
        self.progress.filtering.store(true, Ordering::Release);
        let progress = self.progress.clone();
        encoder.on_submitted_work_done(move || progress.filtered.store(true, Ordering::Release));
    }
}

/// A face camera has a separate 2D HDR target and writes one array layer.
/// The caller owns the 90 degree lens, projection conventions and scene admission.
#[derive(Component, Clone, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct SceneCubeFace {
    pub generation: SceneCubeGeneration,
    pub face: u8,
    pub needs_sky: bool,
    pub target: AssetId<Image>,
}

impl SceneCubeFace {
    /// Bevy reflects world Z on cubemap lookup. This frame matches its native
    /// texel-to-direction conversion, including the top and bottom faces.
    pub fn pose(&self) -> Option<Transform> {
        let (forward, up) = match self.face {
            0 => (Vec3::X, Vec3::Y),
            1 => (Vec3::NEG_X, Vec3::Y),
            2 => (Vec3::Y, Vec3::Z),
            3 => (Vec3::NEG_Y, Vec3::NEG_Z),
            4 => (Vec3::NEG_Z, Vec3::Y),
            5 => (Vec3::Z, Vec3::Y),
            _ => return None,
        };
        Some(Transform::from_translation(self.generation.center).looking_to(forward, up))
    }
}

/// Main-world owner of the only eye allowed to use this published local probe.
#[derive(Component)]
pub struct SceneCubeEye(pub Entity);

/// Fence issued in a render frame extracted after the producer and receiver retire.
#[derive(Component, Clone, Default, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct RetireSceneCube(Arc<AtomicBool>);

impl RetireSceneCube {
    pub fn complete(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

fn retire(fences: Query<&RetireSceneCube, Added<RetireSceneCube>>, mut ctx: RenderContext) {
    for fence in &fences {
        let fence = fence.0.clone();
        ctx.command_encoder()
            .on_submitted_work_done(move || fence.store(true, Ordering::Release));
    }
}

pub struct SceneCubeCapturePlugin;
impl Plugin for SceneCubeCapturePlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins((
            ExtractComponentPlugin::<SceneCubeFace>::default(),
            ExtractComponentPlugin::<RetireSceneCube>::default(),
        ));
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render.add_systems(
                RenderGraph,
                retire
                    .before(RenderGraphSystems::Submit)
                    .after(RenderGraphSystems::Render),
            );
            render.add_systems(
                Core3d,
                capture
                    .after(main_opaque_pass_3d)
                    .before(crate::main_transmissive_pass_3d)
                    .before(main_transparent_pass_3d)
                    .in_set(Core3dSystems::MainPass),
            );
        }
    }
}

fn capture(
    view: ViewQuery<(
        Entity,
        &SceneCubeFace,
        &ExtractedCamera,
        &ExtractedView,
        &Camera3d,
        &ViewTarget,
        &Msaa,
        &RenderVisibleEntities,
    )>,
    skyboxes: Query<(&Skybox, &SkyboxPipelineId, &SkyboxBindGroup)>,
    images: Res<RenderAssets<GpuImage>>,
    opaque: Res<ViewBinnedRenderPhases<Opaque3d>>,
    masked: Res<ViewBinnedRenderPhases<AlphaMask3d>>,
    cache: Res<PipelineCache>,
    mut ctx: RenderContext,
) {
    let (entity, face, camera, view, camera3d, target, msaa, visible) = view.into_inner();
    let Some(NormalizedRenderTarget::Image(image)) = &camera.target else {
        return;
    };
    if face.face >= 6
        || image.handle.id() != face.target
        || !camera.hdr
        || msaa.samples() != 1
        || camera.sorted_camera_index_for_target != 0
        || !matches!(camera3d.depth_load_op, Camera3dDepthLoadOp::Clear(0.0))
    {
        return;
    }
    if face.needs_sky
        && !skyboxes
            .get(entity)
            .is_ok_and(|(_, id, _)| cache.get_render_pipeline(id.0).is_some())
    {
        return;
    }
    let Some(pose) = face.pose() else {
        return;
    };
    if !view
        .world_from_view
        .affine()
        .abs_diff_eq(pose.compute_affine(), 1e-5)
        || !view
            .clip_from_view
            .abs_diff_eq(face.generation.projection().get_clip_from_view(), 1e-5)
        || view.invert_culling
    {
        return;
    }
    let (Some(opaque), Some(masked)) = (
        opaque.get(&view.retained_view_entity),
        masked.get(&view.retained_view_entity),
    ) else {
        return;
    };
    if let Some(meshes) = visible.get::<Mesh3d>() {
        for (_, entity) in meshes.iter_visible() {
            let pipeline = opaque
                .queued_batch(*entity)
                .map(|b| b.pipeline)
                .or_else(|| masked.queued_batch(*entity).map(|b| b.pipeline));
            if pipeline
                .and_then(|id| cache.get_render_pipeline(id))
                .is_none()
            {
                return;
            }
        }
    }
    let Some(cube) = images.get(&face.generation.source) else {
        return;
    };
    let cube = &cube.texture;
    let src = target.main_texture();
    if src.format() != TextureFormat::Rgba16Float
        || cube.format() != src.format()
        || src.width() != src.height()
        || cube.width() != src.width()
        || cube.height() != src.height()
        || cube.depth_or_array_layers() != 6
        || src.depth_or_array_layers() != 1
        || view.viewport.xy() != UVec2::ZERO
        || view.viewport.zw() != UVec2::splat(src.width())
        || !src.usage().contains(TextureUsages::COPY_SRC)
        || !cube.usage().contains(TextureUsages::COPY_DST)
    {
        return;
    }
    let progress = &face.generation.progress;
    let mut locked = progress.gpu_source.lock().unwrap();
    if *locked.get_or_insert(cube.id()) != cube.id() {
        return;
    }
    drop(locked);
    let bit = 1u8 << face.face;
    if progress.submitted.fetch_or(bit, Ordering::AcqRel) & bit != 0 {
        return;
    }
    let diagnostics = ctx.diagnostic_recorder();
    let encoder = ctx.command_encoder();
    let diagnostics = diagnostics.as_deref();
    let span = diagnostics.time_span(encoder, "scene_cube_face_copy");
    encoder.copy_texture_to_texture(
        src.as_image_copy(),
        TexelCopyTextureInfo {
            texture: cube,
            mip_level: 0,
            origin: Origin3d {
                x: 0,
                y: 0,
                z: u32::from(face.face),
            },
            aspect: TextureAspect::All,
        },
        src.size(),
    );
    span.end(encoder);
    let progress = progress.clone();
    encoder.on_submitted_work_done(move || {
        progress.complete.fetch_or(bit, Ordering::AcqRel);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn obsolete_face_or_filter_callback_cannot_publish_new_generation() {
        let old = SceneCubeGeneration::new(Handle::default(), Vec3::ZERO, 0.1);
        let new = SceneCubeGeneration::new(Handle::default(), Vec3::ZERO, 0.1);
        let gpu = TextureId::new();
        *old.progress.gpu_source.lock().unwrap() = Some(gpu);
        old.progress.complete.store(0x1f, Ordering::Release);
        assert!(!old.filter_ready(old.source.id(), gpu));
        old.progress.complete.fetch_or(0x20, Ordering::AcqRel);
        assert!(old.filter_ready(old.source.id(), gpu));
        assert!(!old.filter_ready(old.source.id(), TextureId::new()));
        old.progress.filtered.store(true, Ordering::Release);
        assert!(!new.published());
        assert_eq!(new.faces_complete(), 0);
    }
}
