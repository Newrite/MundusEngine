//! A current-view opaque color/depth input for forward transparent materials.
use bevy_app::{App, Plugin};
use bevy_asset::{AssetServer, embedded_asset};
use bevy_core_pipeline::{
    FullscreenShader,
    core_3d::{main_opaque_pass_3d, main_transparent_pass_3d, prepare_core_3d_depth_textures},
    schedule::{Core3d, Core3dSystems},
};
use bevy_ecs::prelude::*;
use bevy_render::{
    Render, RenderApp, RenderStartup, RenderSystems,
    diagnostic::RecordDiagnostics,
    extract_component::{ExtractComponent, ExtractComponentPlugin},
    render_resource::{binding_types::*, *},
    renderer::{RenderContext, RenderDevice, ViewQuery},
    view::{
        Msaa, ViewDepthStencilTexture, ViewTarget, ViewUniform, ViewUniformOffset, ViewUniforms,
    },
};

/// Attach to an HDR camera with sampleable single-sample depth. A space revision
/// change releases its old snapshot. The pass overwrites every texel every frame.
#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct OpaqueSnapshot {
    pub space_revision: u64,
}

/// Installs the opt-in half-resolution opaque color/depth pass.
pub struct OpaqueSnapshotPlugin;

impl Plugin for OpaqueSnapshotPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "opaque_snapshot.wesl");
        app.add_plugins(ExtractComponentPlugin::<OpaqueSnapshot>::default());
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render
                .add_systems(RenderStartup, init)
                .add_systems(
                    Render,
                    prepare
                        .after(prepare_core_3d_depth_textures)
                        .in_set(RenderSystems::PrepareResources),
                )
                .add_systems(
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

/// Opaque color/depth storage owned by one extracted camera entity.
#[derive(Component)]
pub struct SnapshotTexture {
    texture: Texture,
    pub(crate) view: TextureView,
    revision: u64,
}

#[derive(Resource)]
struct SnapshotPipeline {
    layout: BindGroupLayoutDescriptor,
    id: CachedRenderPipelineId,
}

fn init(
    mut commands: Commands,
    cache: Res<PipelineCache>,
    assets: Res<AssetServer>,
    fullscreen: Res<FullscreenShader>,
) {
    let layout = BindGroupLayoutDescriptor::new(
        "opaque snapshot input",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::FRAGMENT,
            (
                texture_2d(TextureSampleType::Float { filterable: false }),
                texture_depth_2d(),
                uniform_buffer::<ViewUniform>(true),
            ),
        ),
    );
    let id = cache.queue_render_pipeline(RenderPipelineDescriptor {
        label: Some("opaque snapshot".into()),
        layout: vec![layout.clone()],
        vertex: fullscreen.to_vertex_state(),
        fragment: Some(FragmentState {
            shader: assets.load("embedded://bevy_pbr/opaque_snapshot.wesl"),
            targets: vec![Some(ColorTargetState {
                format: TextureFormat::Rgba16Float,
                blend: None,
                write_mask: ColorWrites::ALL,
            })],
            ..Default::default()
        }),
        ..Default::default()
    });
    commands.insert_resource(SnapshotPipeline { layout, id });
}

fn prepare(
    mut commands: Commands,
    device: Res<RenderDevice>,
    views: Query<(
        Entity,
        &OpaqueSnapshot,
        &ViewTarget,
        &ViewDepthStencilTexture,
        &Msaa,
        Option<&SnapshotTexture>,
    )>,
    removed: Query<Entity, (With<SnapshotTexture>, Without<OpaqueSnapshot>)>,
) {
    for entity in &removed {
        commands.entity(entity).remove::<SnapshotTexture>();
    }
    for (entity, settings, target, depth, msaa, previous) in &views {
        let color = target.main_texture();
        let depth = depth.texture();
        if target.main_texture_format() != TextureFormat::Rgba16Float
            || msaa.samples() != 1
            || !color.usage().contains(TextureUsages::TEXTURE_BINDING)
            || !depth.usage().contains(TextureUsages::TEXTURE_BINDING)
            || depth.size() != color.size()
            || depth.sample_count() != 1
        {
            if previous.is_some() {
                commands.entity(entity).remove::<SnapshotTexture>();
            }
            continue;
        }
        let size = Extent3d {
            width: color.width().div_ceil(2),
            height: color.height().div_ceil(2),
            depth_or_array_layers: 1,
        };
        if previous.is_some_and(|old| {
            old.texture.size() == size && old.revision == settings.space_revision
        }) {
            continue;
        }
        let texture = device.create_texture(&TextureDescriptor {
            label: Some("view opaque radiance and linear depth"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Rgba16Float,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&TextureViewDescriptor::default());
        commands.entity(entity).insert(SnapshotTexture {
            texture,
            view,
            revision: settings.space_revision,
        });
    }
}

fn capture(
    view: ViewQuery<(
        &ViewTarget,
        &ViewDepthStencilTexture,
        &SnapshotTexture,
        &ViewUniformOffset,
        &OpaqueSnapshot,
    )>,
    cache: Res<PipelineCache>,
    pipeline: Res<SnapshotPipeline>,
    uniforms: Res<ViewUniforms>,
    mut ctx: RenderContext,
) {
    let (target, depth, snapshot, offset, settings) = view.into_inner();
    let bindings = depth
        .attachment
        .depth_stencil_views()
        .depth_only_view()
        .zip(uniforms.uniforms.binding())
        .filter(|_| settings.space_revision == snapshot.revision)
        .map(|(depth, uniform)| {
            ctx.render_device().create_bind_group(
                "opaque snapshot source",
                &cache.get_bind_group_layout(&pipeline.layout),
                &BindGroupEntries::sequential((target.main_texture_view(), depth, uniform)),
            )
        });
    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
        label: Some("opaque snapshot"),
        color_attachments: &[Some(RenderPassColorAttachment {
            view: &snapshot.view,
            depth_slice: None,
            resolve_target: None,
            // Clear invalidates prior-frame color even while the writer pipeline compiles.
            ops: Operations {
                load: LoadOp::Clear(Default::default()),
                store: StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    let span = diagnostics.pass_span(&mut pass, "opaque_snapshot");
    if let (Some(gpu), Some(bindings)) = (cache.get_render_pipeline(pipeline.id), bindings.as_ref())
    {
        pass.set_render_pipeline(gpu);
        pass.set_bind_group(0, bindings, &[offset.offset]);
        pass.draw(0..3, 0..1);
    }
    span.end(&mut pass);
}
