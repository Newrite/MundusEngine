//! Main-eye selection depth and a display-space silhouette below egui.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use bevy::{
    asset::embedded_asset,
    camera::MainPassResolutionOverride,
    core_pipeline::{
        Core3d, Core3dSystems, FullscreenShader,
        core_3d::{CORE_3D_DEPTH_FORMAT, Transparent3d},
    },
    diagnostic::FrameCount,
    pbr::{SelectionDepthDraw, SelectionDepthPipelines, SelectionDepthResult},
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderStartup, RenderSystems,
        camera::ExtractedCamera,
        render_phase::ViewSortedRenderPhases,
        render_resource::*,
        renderer::{RenderContext, RenderDevice, ViewQuery},
        view::{ExtractedView, ViewDepthStencilTexture, ViewTarget},
    },
};

#[derive(Resource, Default)]
pub(crate) struct SelectionOutline {
    camera: Option<Entity>,
    draws: Vec<SelectionDepthDraw>,
    scratch: Vec<SelectionDepthDraw>,
    revision: u64,
    lookup_pending: bool,
    rendered: Arc<Mutex<Option<u64>>>,
}

impl SelectionOutline {
    pub(crate) fn update(
        &mut self,
        camera: Option<Entity>,
        lookup_pending: bool,
        resolve: impl FnOnce(&mut Vec<SelectionDepthDraw>),
    ) {
        self.lookup_pending = lookup_pending;
        self.scratch.clear();
        resolve(&mut self.scratch);
        if self.draws != self.scratch || self.camera != camera {
            std::mem::swap(&mut self.draws, &mut self.scratch);
            self.camera = camera;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    #[cfg(feature = "render-debug")]
    pub(super) fn geometry_selection(&self, camera: Entity) -> (&[SelectionDepthDraw], bool) {
        let draws = if self.camera == Some(camera) { &self.draws[..] } else { &[] };
        (draws, self.lookup_pending)
    }

    pub(crate) fn ready_for_capture(&self) -> bool {
        !self.lookup_pending
            && (self.draws.is_empty()
                || *self.rendered.lock().expect("selection render receipt") == Some(self.revision))
    }
}

#[derive(Resource, Default)]
struct ExtractedSelection {
    camera: Option<Entity>,
    draws: Vec<(SelectionDepthDraw, Entity)>,
    revision: u64,
    rendered: Option<Arc<Mutex<Option<u64>>>>,
}

fn extract(selection: Extract<Res<SelectionOutline>>, mut extracted: ResMut<ExtractedSelection>) {
    extracted.camera = selection.camera;
    extracted.draws.clear();
    // PBR queues 3D meshes by MainEntity, with the reserved render-side
    // placeholder even if an auxiliary component has a synced entity.
    extracted.draws.extend(
        selection
            .draws
            .iter()
            .map(|&part| (part, Entity::PLACEHOLDER)),
    );
    extracted.revision = selection.revision;
    extracted.rendered = Some(selection.rendered.clone());
}

fn request_blended_rows(
    selection: Res<ExtractedSelection>,
    eyes: Query<&ExtractedView>,
    mut phases: ResMut<ViewSortedRenderPhases<Transparent3d>>,
) {
    if selection.draws.is_empty() {
        return;
    }
    for view in &eyes {
        let retained = view.retained_view_entity;
        if retained.auxiliary_entity.is_none()
            && Some(retained.main_entity.id()) == selection.camera
            && let Some(phase) = phases.get_mut(&retained)
        {
            phase.request_direct_rows(selection.draws.iter().filter_map(|(draw, render)| {
                draw.row.is_none().then_some((*render, draw.entity.into()))
            }));
        }
    }
}

#[derive(Resource)]
struct Composite {
    layout: BindGroupLayoutDescriptor,
    shader: Handle<Shader>,
}

#[derive(Default)]
struct Targets {
    depth: Option<(Extent3d, TextureView)>,
    pipelines: HashMap<TextureFormat, CachedRenderPipelineId>,
    depth_pipelines: SelectionDepthPipelines,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub(super) struct SelectionOutlinePass;

pub(crate) fn install(app: &mut App) {
    embedded_asset!(app, "selection_outline.wgsl");
    bevy::pbr::install_selection_depth(app);
    app.init_resource::<SelectionOutline>();
    app.sub_app_mut(RenderApp)
        .init_resource::<ExtractedSelection>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(RenderStartup, init)
        .add_systems(
            Render,
            request_blended_rows
                .in_set(RenderSystems::PrepareResources)
                .before(RenderSystems::PrepareResourcesBatchPhases),
        )
        .add_systems(
            Core3d,
            render
                .in_set(SelectionOutlinePass)
                .after(Core3dSystems::PostProcess)
                .before(bevy_egui::render::egui_pass),
        );
}

fn init(mut commands: Commands, assets: Res<AssetServer>) {
    commands.insert_resource(Composite {
        layout: BindGroupLayoutDescriptor::new(
            "selection outline depth inputs",
            &[depth_input(0), depth_input(1)],
        ),
        shader: bevy::asset::load_embedded_asset!(assets.as_ref(), "selection_outline.wgsl"),
    });
}

fn depth_input(binding: u32) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: ShaderStages::FRAGMENT,
        ty: BindingType::Texture {
            sample_type: TextureSampleType::Depth,
            view_dimension: TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

#[expect(clippy::too_many_arguments, reason = "Bevy camera render system")]
fn render(
    world: &World,
    eye: ViewQuery<(
        Entity,
        &ExtractedView,
        &ExtractedCamera,
        &ViewTarget,
        &ViewDepthStencilTexture,
        Option<&MainPassResolutionOverride>,
    )>,
    selection: Res<ExtractedSelection>,
    composite: Res<Composite>,
    fullscreen: Res<FullscreenShader>,
    cache: Res<PipelineCache>,
    device: Res<RenderDevice>,
    frame: Res<FrameCount>,
    mut targets: Local<Targets>,
    mut ctx: RenderContext,
) {
    let (eye, view, camera, target, scene, resolution) = eye.into_inner();
    if Some(view.retained_view_entity.main_entity.id()) != selection.camera {
        return;
    }
    if selection.draws.is_empty() {
        report(
            frame.0,
            selection.revision,
            0,
            0,
            &SelectionDepthResult::default(),
            Extent3d::default(),
        );
        return;
    }

    let format = target.main_texture_format();
    let pipeline = *targets.pipelines.entry(format).or_insert_with(|| {
        cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("selected placement outline".into()),
            layout: vec![composite.layout.clone()],
            vertex: fullscreen.to_vertex_state(),
            fragment: Some(FragmentState {
                shader: composite.shader.clone(),
                targets: vec![Some(ColorTargetState {
                    format,
                    blend: Some(BlendState::ALPHA_BLENDING),
                    write_mask: ColorWrites::COLOR,
                })],
                ..default()
            }),
            ..default()
        })
    });
    let Some(pipeline) = cache.get_render_pipeline(pipeline) else {
        return;
    };
    let size = scene.texture().size();
    let Targets {
        depth,
        depth_pipelines,
        ..
    } = &mut *targets;
    if depth
        .as_ref()
        .is_none_or(|(allocated, _)| *allocated != size)
    {
        let texture = device.create_texture(&TextureDescriptor {
            label: Some("selected placement depth"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: CORE_3D_DEPTH_FORMAT,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        *depth = Some((size, texture.create_view(&TextureViewDescriptor::default())));
    }
    let selected_depth = &depth.as_ref().expect("selected placement depth").1;
    let result = bevy::pbr::draw_selection_depth(
        world,
        eye,
        view,
        camera,
        resolution,
        &selection.draws,
        depth_pipelines,
        selected_depth,
        &mut ctx,
    );
    if result.pending {
        report(frame.0, selection.revision, 1, 0, &result, size);
        return;
    }
    let mut composite_passes = 0;
    if result.draws > 0 {
        let bind = device.create_bind_group(
            "selection outline depth inputs",
            &cache.get_bind_group_layout(&composite.layout),
            &BindGroupEntries::sequential((selected_depth, &scene.attachment.texture.default_view)),
        );
        let mut pass = ctx
            .command_encoder()
            .begin_render_pass(&RenderPassDescriptor {
                label: Some("selected placement outline"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: target.main_texture_view(),
                    resolve_target: None,
                    depth_slice: None,
                    ops: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                ..default()
            });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.draw(0..3, 0..1);
        composite_passes = 1;
    }
    report(
        frame.0,
        selection.revision,
        1,
        composite_passes,
        &result,
        size,
    );
    if let Some(rendered) = &selection.rendered {
        *rendered.lock().expect("selection render receipt") = Some(selection.revision);
    }
}

fn report(
    frame: u32,
    revision: u64,
    depth_passes: u32,
    composite_passes: u32,
    result: &SelectionDepthResult,
    size: Extent3d,
) {
    debug!(target: "mundus_selection_outline", frame, revision, depth_passes, composite_passes,
        depth_draws = result.draws, index_references = result.index_references,
        vertex_references = result.vertex_references, row_uploads = result.row_uploads, depth_width = size.width,
        depth_height = size.height, pending = result.pending, "selection outline GPU work");
}
