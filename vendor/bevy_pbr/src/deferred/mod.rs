use crate::{
    MeshPipeline, MeshPipelineKey, MeshPipelineSystems, MeshViewBindGroup, ScreenSpaceTimingProbe,
    ViewKeyCache,
    irradiance_volume::IRRADIANCE_VOLUMES_ARE_USABLE,
    render::{InactiveContactOffsets, ShadingOffViewBinding, append_lighting_texture_shader_defs},
    screen_space_timing as replay,
};
use bevy_app::prelude::*;
use bevy_asset::{embedded_asset, load_embedded_asset, AssetServer, Handle};
use bevy_core_pipeline::{
    core_3d::main_opaque_pass_3d,
    deferred::{
        copy_lighting_id::DeferredLightingIdDepthTexture, DEFERRED_LIGHTING_PASS_ID_DEPTH_FORMAT,
    },
    prepass::DeferredPrepass,
    schedule::{Core3d, Core3dSystems},
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::prelude::*;
use bevy_render::{
    camera::ExtractedCamera,
    diagnostic::RecordDiagnostics,
    extract_component::{
        ComponentUniforms, ExtractComponent, ExtractComponentPlugin, UniformComponentPlugin,
    },
    render_resource::{binding_types::uniform_buffer, *},
    renderer::{RenderContext, ViewQuery},
    view::{ExtractedView, ViewTarget},
    Render, RenderApp, RenderSystems,
};
use bevy_render::{GpuResourceAppExt, RenderStartup};
use bevy_shader::Shader;
use bevy_utils::default;

#[cfg(feature = "render-debug")]
mod diagnostic;
#[cfg(feature = "render-debug")]
pub use diagnostic::{
    DeferredDiagnosticError, DeferredDiagnosticOutput, DeferredFrameDiagnostic,
    IrradianceAtlasBindings, IrradianceBindingLayout, ViewIrradianceBindingDiagnostic,
};
#[cfg(feature = "render-debug")]
#[doc(hidden)]
pub use diagnostic::DiagnosticParam;

pub struct DeferredPbrLightingPlugin;

pub const DEFAULT_PBR_DEFERRED_LIGHTING_PASS_ID: u8 = 1;

/// Component with a `depth_id` for specifying which corresponding materials should be rendered by this specific PBR deferred lighting pass.
///
/// Will be automatically added to entities with the [`DeferredPrepass`] component that don't already have a [`PbrDeferredLightingDepthId`].
#[derive(Component, Clone, Copy, ExtractComponent, ShaderType)]
#[extract_app(RenderApp)]
pub struct PbrDeferredLightingDepthId {
    depth_id: u32,

    #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
    _webgl2_padding_0: f32,
    #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
    _webgl2_padding_1: f32,
    #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
    _webgl2_padding_2: f32,
}

impl PbrDeferredLightingDepthId {
    pub fn new(value: u8) -> PbrDeferredLightingDepthId {
        PbrDeferredLightingDepthId {
            depth_id: value as u32,

            #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
            _webgl2_padding_0: 0.0,
            #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
            _webgl2_padding_1: 0.0,
            #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
            _webgl2_padding_2: 0.0,
        }
    }

    pub fn set(&mut self, value: u8) {
        self.depth_id = value as u32;
    }

    pub fn get(&self) -> u8 {
        self.depth_id as u8
    }
}

impl Default for PbrDeferredLightingDepthId {
    fn default() -> Self {
        PbrDeferredLightingDepthId {
            depth_id: DEFAULT_PBR_DEFERRED_LIGHTING_PASS_ID as u32,

            #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
            _webgl2_padding_0: 0.0,
            #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
            _webgl2_padding_1: 0.0,
            #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
            _webgl2_padding_2: 0.0,
        }
    }
}

impl Plugin for DeferredPbrLightingPlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins((
            ExtractComponentPlugin::<PbrDeferredLightingDepthId>::default(),
            UniformComponentPlugin::<PbrDeferredLightingDepthId>::default(),
        ))
        .add_systems(PostUpdate, insert_deferred_lighting_pass_id_component);

        embedded_asset!(app, "deferred_lighting.wesl");

        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app
            .init_gpu_resource::<SpecializedRenderPipelines<DeferredLightingLayout>>()
            .add_systems(
                RenderStartup,
                init_deferred_lighting_layout.after(MeshPipelineSystems),
            )
            .add_systems(
                Render,
                prepare_deferred_lighting_pipelines.in_set(RenderSystems::Prepare),
            )
            .add_systems(
                Core3d,
                deferred_lighting
                    .before(main_opaque_pass_3d)
                    .in_set(Core3dSystems::MainPass),
            );
    }
}

pub fn deferred_lighting(
    view: ViewQuery<(
        &MeshViewBindGroup,
        &ViewTarget,
        &DeferredLightingIdDepthTexture,
        &DeferredLightingPipeline,
        Option<&InactiveContactOffsets>,
        Option<&ShadingOffViewBinding>,
    )>,
    pipeline_cache: Res<PipelineCache>,
    deferred_lighting_layout: Res<DeferredLightingLayout>,
    deferred_lighting_pass_id: Res<ComponentUniforms<PbrDeferredLightingDepthId>>,
    frame: Option<Res<FrameCount>>,
    probe: Option<Res<ScreenSpaceTimingProbe>>,
    control: Option<Res<replay::AoReplayControl>>,
    mut cached_off: Local<
        Option<(
            ScreenSpaceTimingProbe,
            CachedRenderPipelineId,
            CachedRenderPipelineId,
        )>,
    >,
    #[cfg(feature = "render-debug")] diagnostic: diagnostic::DiagnosticParam,
    mut ctx: RenderContext,
) {
    let (
        mesh_view_bind_group,
        target,
        deferred_lighting_id_depth_texture,
        deferred_lighting_pipeline,
        inactive_contact,
        off_binding,
    ) = view.into_inner();

    let Some(pipeline) = pipeline_cache.get_render_pipeline(deferred_lighting_pipeline.pipeline_id)
    else {
        return;
    };

    let Some(deferred_lighting_pass_id_binding) = deferred_lighting_pass_id.uniforms().binding()
    else {
        return;
    };

    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let probe = probe.as_deref().copied().filter(|_| {
        diagnostics.is_some()
            && ctx.render_device().features().contains(
                WgpuFeatures::TIMESTAMP_QUERY_INSIDE_ENCODERS
                    | WgpuFeatures::TIMESTAMP_QUERY_INSIDE_PASSES,
            )
    });
    let phase_replay =
        probe.filter(|probe| probe.paired() && (probe.ao() || inactive_contact.is_some()));
    let mut warming_off = false;
    let off_draw = phase_replay.and_then(|probe| {
        off_binding
            .filter(|binding| binding.probe == probe)
            .and_then(|binding| {
                let stock = deferred_lighting_pipeline.pipeline_id;
                let disabled = match *cached_off {
                    Some((effect, source, id)) if effect == probe && source == stock => id,
                    _ => {
                        let source = pipeline_cache.get_render_pipeline_descriptor(stock);
                        if probe.ao()
                            && !source
                                .fragment
                                .as_ref()
                                .is_some_and(replay::reads_prepared_ao)
                        {
                            return None;
                        }
                        let descriptor = replay::off_variant(source, binding)?;
                        let id = pipeline_cache.queue_render_pipeline(descriptor);
                        *cached_off = Some((probe, stock, id));
                        id
                    }
                };
                let compiled = pipeline_cache.get_render_pipeline(disabled);
                warming_off = compiled.is_none();
                compiled.map(|compiled| (compiled, binding))
            })
    });

    let bind_group_2 = ctx.render_device().create_bind_group(
        "deferred_lighting_layout_group_2",
        &pipeline_cache.get_bind_group_layout(&deferred_lighting_layout.bind_group_layout_2),
        &BindGroupEntries::single(deferred_lighting_pass_id_binding),
    );

    #[cfg(feature = "render-debug")]
    let diagnostic_draw = diagnostic.prepare(
        &ctx,
        &pipeline_cache,
        deferred_lighting_pipeline.pipeline_id,
        frame.as_deref(),
    );

    let mut render_pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
        label: Some("deferred_lighting"),
        color_attachments: &[Some(target.get_color_attachment())],
        depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
            view: &deferred_lighting_id_depth_texture.texture.default_view,
            depth_ops: Some(Operations {
                load: LoadOp::Load,
                store: StoreOp::Discard,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    let pass_span = diagnostics.pass_span(&mut render_pass, "deferred_lighting");

    render_pass.set_render_pipeline(pipeline);

    render_pass.set_bind_group(
        0,
        &mesh_view_bind_group.main,
        &mesh_view_bind_group.main_offsets,
    );
    render_pass.set_bind_group(1, &mesh_view_bind_group.binding_array, &[]);
    render_pass.set_bind_group(2, &bind_group_2, &[]);
    let on = &mesh_view_bind_group.main_offsets;
    if let Some(frame) = frame {
        if let Some(probe) =
            phase_replay.filter(|probe| !warming_off && (!probe.ao() || off_draw.is_some()))
        {
            let mut numbers = [0; 3];
            let sequence = replay::sequence(probe, off_draw.is_some(), frame.0, control.is_some());
            for &mode in sequence.arms {
                let (draw_pipeline, group, offsets) = match sequence.shader_mode(mode) {
                    0 => (pipeline, &mesh_view_bind_group.main, on),
                    1 => (
                        pipeline,
                        &mesh_view_bind_group.main,
                        &inactive_contact
                            .expect("zero-step arm requires contact uniforms")
                            .0,
                    ),
                    _ => {
                        let (disabled, binding) =
                            off_draw.expect("compiled-off arm has a view binding");
                        (disabled, &binding.group, &binding.offsets)
                    }
                };
                let span = diagnostics.time_span(
                    &mut render_pass,
                    format!(
                        "{}_replay_deferred_{}_{}",
                        sequence.label,
                        replay::MODES[mode],
                        numbers[mode]
                    ),
                );
                numbers[mode] += 1;
                render_pass.set_render_pipeline(draw_pipeline);
                render_pass.set_bind_group(0, group, offsets);
                render_pass.draw(0..3, 0..1);
                span.end(&mut render_pass);
            }
            render_pass.set_render_pipeline(pipeline);
            render_pass.set_bind_group(0, &mesh_view_bind_group.main, on);
        } else if let (Some(ScreenSpaceTimingProbe::DeferredContactTrace), Some(inactive)) =
            (probe, inactive_contact)
        {
            let off = &inactive.0;
            let order = if frame.0.is_multiple_of(2) {
                [
                    ("contact_steps_off_first", off),
                    ("contact_steps_on_first", on),
                    ("contact_steps_on_second", on),
                    ("contact_steps_off_second", off),
                ]
            } else {
                [
                    ("contact_steps_on_first", on),
                    ("contact_steps_off_first", off),
                    ("contact_steps_off_second", off),
                    ("contact_steps_on_second", on),
                ]
            };
            // This pipeline writes color without blending and only reads the ID
            // depth attachment. Repeat the same fullscreen draw with frozen view
            // resources. The ordinary last draw restores the requested output.
            for (label, offsets) in order {
                let span = diagnostics.time_span(&mut render_pass, label);
                render_pass.set_bind_group(0, &mesh_view_bind_group.main, offsets);
                render_pass.draw(0..3, 0..1);
                span.end(&mut render_pass);
            }
            render_pass.set_bind_group(0, &mesh_view_bind_group.main, on);
        }
    }
    #[cfg(feature = "render-debug")]
    if let Some(draw) = &diagnostic_draw {
        render_pass.set_render_pipeline(draw.pipeline);
        render_pass.set_bind_group(3, &draw.group, &[]);
    }
    render_pass.draw(0..3, 0..1);
    pass_span.end(&mut render_pass);
}

#[derive(Resource)]
pub struct DeferredLightingLayout {
    mesh_pipeline: MeshPipeline,
    bind_group_layout_2: BindGroupLayoutDescriptor,
    deferred_lighting_shader: Handle<Shader>,
}

#[derive(Component)]
pub struct DeferredLightingPipeline {
    pub pipeline_id: CachedRenderPipelineId,
}

impl SpecializedRenderPipeline for DeferredLightingLayout {
    type Key = MeshPipelineKey;

    fn specialize(&self, key: Self::Key) -> RenderPipelineDescriptor {
        let mut shader_defs = Vec::new();

        // Let the shader code know that it's running in a deferred pipeline.
        shader_defs.push("DEFERRED_LIGHTING_PIPELINE".into());
        if self.mesh_pipeline.spot_shadow_fades {
            shader_defs.push("SPOT_SHADOW_FADES".into());
        }

        #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
        shader_defs.push("WEBGL2".into());

        key.append_tonemapping_shader_defs(&mut shader_defs);

        if key.contains(MeshPipelineKey::SCREEN_SPACE_AMBIENT_OCCLUSION) {
            shader_defs.push("SCREEN_SPACE_AMBIENT_OCCLUSION".into());
        }

        if key.contains(MeshPipelineKey::ENVIRONMENT_MAP) {
            shader_defs.push("ENVIRONMENT_MAP".into());
        }

        if key.contains(MeshPipelineKey::IRRADIANCE_VOLUME) && IRRADIANCE_VOLUMES_ARE_USABLE {
            shader_defs.push("IRRADIANCE_VOLUME".into());
        }

        if key.contains(MeshPipelineKey::NORMAL_PREPASS) {
            shader_defs.push("NORMAL_PREPASS".into());
        }

        if key.contains(MeshPipelineKey::DEPTH_PREPASS) {
            shader_defs.push("DEPTH_PREPASS".into());
        }

        if key.contains(MeshPipelineKey::MOTION_VECTOR_PREPASS) {
            shader_defs.push("MOTION_VECTOR_PREPASS".into());
        }

        if key.contains(MeshPipelineKey::SCREEN_SPACE_REFLECTIONS) {
            shader_defs.push("SCREEN_SPACE_REFLECTIONS".into());
        }

        if key.contains(MeshPipelineKey::CONTACT_SHADOWS) {
            shader_defs.push("CONTACT_SHADOWS".into());
        }
        if key.contains(MeshPipelineKey::DIRECT_SUN_SEGMENTS) {
            shader_defs.push("DIRECT_SUN_SEGMENTS".into());
        }
        if key.contains(MeshPipelineKey::STATIC_SUN_TILES) {
            shader_defs.push("STATIC_SUN_TILES".into());
        }

        if key.contains(MeshPipelineKey::HAS_PREVIOUS_SKIN) {
            shader_defs.push("HAS_PREVIOUS_SKIN".into());
        }

        if key.contains(MeshPipelineKey::HAS_PREVIOUS_MORPH) {
            shader_defs.push("HAS_PREVIOUS_MORPH".into());
        }

        if key.contains(MeshPipelineKey::DISTANCE_FOG) {
            shader_defs.push("DISTANCE_FOG".into());
        }
        if key.contains(MeshPipelineKey::ATMOSPHERE) {
            shader_defs.push("ATMOSPHERE".into());
        }
        shader_defs.push("STANDARD_MATERIAL_CLEARCOAT".into());

        // Always true, since we're in the deferred lighting pipeline
        shader_defs.push("DEFERRED_PREPASS".into());

        key.append_shadow_filter_shader_defs(&mut shader_defs);
        self.mesh_pipeline
            .append_lighting_resource_shader_defs(&mut shader_defs);

        #[cfg(feature = "experimental_pbr_pcss")]
        shader_defs.push("PCSS_SAMPLERS_AVAILABLE".into());

        #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
        shader_defs.push("SIXTEEN_BYTE_ALIGNMENT".into());

        append_lighting_texture_shader_defs(&mut shader_defs);

        let layout = self.mesh_pipeline.get_view_layout(key.into());
        RenderPipelineDescriptor {
            label: Some("deferred_lighting_pipeline".into()),
            layout: vec![
                layout.main_layout,
                layout.binding_array_layout,
                self.bind_group_layout_2.clone(),
            ],
            vertex: VertexState {
                shader: self.deferred_lighting_shader.clone(),
                shader_defs: shader_defs.clone(),
                ..default()
            },
            fragment: Some(FragmentState {
                shader: self.deferred_lighting_shader.clone(),
                shader_defs,
                targets: vec![Some(ColorTargetState {
                    format: key.target_format(),
                    blend: None,
                    write_mask: ColorWrites::ALL,
                })],
                ..default()
            }),
            depth_stencil: Some(DepthStencilState {
                format: DEFERRED_LIGHTING_PASS_ID_DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(CompareFunction::Equal),
                stencil: StencilState {
                    front: StencilFaceState::IGNORE,
                    back: StencilFaceState::IGNORE,
                    read_mask: 0,
                    write_mask: 0,
                },
                bias: DepthBiasState {
                    constant: 0,
                    slope_scale: 0.0,
                    clamp: 0.0,
                },
            }),
            ..default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_asset::RenderAssetUsages;
    use bevy_mesh::{Mesh, MeshVertexBufferLayouts};
    use bevy_shader::ShaderDefVal;

    #[test]
    fn forward_and_deferred_shader_variants_preserve_key_definitions() {
        let empty_layout = BindGroupLayoutDescriptor::new("unused test layout", &[]);
        let mesh_pipeline = MeshPipeline {
            spot_shadow_fades: false,
            view_layouts: crate::MeshPipelineViewLayouts::for_specialization_test(),
            clustered_forward_buffer_binding_type: BufferBindingType::Uniform,
            mesh_layouts: crate::MeshLayouts {
                model_only: empty_layout.clone(),
                lightmapped: empty_layout.clone(),
                skinned: empty_layout.clone(),
                skinned_motion: empty_layout.clone(),
                morphed: empty_layout.clone(),
                morphed_motion: empty_layout.clone(),
                morphed_skinned: empty_layout.clone(),
                morphed_skinned_motion: empty_layout.clone(),
            },
            shader: Handle::default(),
            per_object_buffer_batch_size: None,
            binding_arrays_are_usable: true,
            clustered_decals_are_usable: true,
            skins_use_uniform_buffers: false,
            metadata_use_uniform_buffers: false,
        };
        let deferred = DeferredLightingLayout {
            mesh_pipeline: mesh_pipeline.clone(),
            bind_group_layout_2: empty_layout,
            deferred_lighting_shader: Handle::default(),
        };
        let mut layouts = MeshVertexBufferLayouts::default();
        let mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        )
        .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, vec![[0.0; 3]; 3]);
        let vertex_layout = mesh.get_mesh_vertex_buffer_layout(&mut layouts);
        use MeshPipelineKey as Key;
        let tonemaps = [
            (Key::empty(), None),
            (
                Key::TONEMAP_IN_SHADER | Key::TONEMAP_METHOD_RESERVED_BITS,
                None,
            ),
            (
                Key::TONEMAP_IN_SHADER | Key::TONEMAP_METHOD_LINEAR,
                Some("TONEMAP_METHOD_LINEAR"),
            ),
            (
                Key::TONEMAP_IN_SHADER | Key::TONEMAP_METHOD_REINHARD,
                Some("TONEMAP_METHOD_REINHARD"),
            ),
            (
                Key::TONEMAP_IN_SHADER | Key::TONEMAP_METHOD_REINHARD_LUMINANCE,
                Some("TONEMAP_METHOD_REINHARD_LUMINANCE"),
            ),
            (
                Key::TONEMAP_IN_SHADER | Key::TONEMAP_METHOD_ACES_FITTED,
                Some("TONEMAP_METHOD_ACES_FITTED"),
            ),
            (
                Key::TONEMAP_IN_SHADER | Key::TONEMAP_METHOD_AGX,
                Some("TONEMAP_METHOD_AGX"),
            ),
            (
                Key::TONEMAP_IN_SHADER | Key::TONEMAP_METHOD_SOMEWHAT_BORING_DISPLAY_TRANSFORM,
                Some("TONEMAP_METHOD_SOMEWHAT_BORING_DISPLAY_TRANSFORM"),
            ),
            (
                Key::TONEMAP_IN_SHADER | Key::TONEMAP_METHOD_BLENDER_FILMIC,
                Some("TONEMAP_METHOD_BLENDER_FILMIC"),
            ),
            (
                Key::TONEMAP_IN_SHADER | Key::TONEMAP_METHOD_TONY_MC_MAPFACE,
                Some("TONEMAP_METHOD_TONY_MC_MAPFACE"),
            ),
            (
                Key::TONEMAP_IN_SHADER | Key::TONEMAP_METHOD_PBR_NEUTRAL,
                Some("TONEMAP_METHOD_PBR_NEUTRAL"),
            ),
        ];
        let filters = [
            (
                Key::SHADOW_FILTER_METHOD_HARDWARE_2X2,
                Some("SHADOW_FILTER_METHOD_HARDWARE_2X2"),
            ),
            (
                Key::SHADOW_FILTER_METHOD_GAUSSIAN,
                Some("SHADOW_FILTER_METHOD_GAUSSIAN"),
            ),
            (
                Key::SHADOW_FILTER_METHOD_TEMPORAL,
                Some("SHADOW_FILTER_METHOD_TEMPORAL"),
            ),
            (Key::SHADOW_FILTER_METHOD_RESERVED_BITS, None),
        ];
        for (tonemap, method) in tonemaps {
            for (filter, filter_def) in filters {
                let key = Key::from_target_format(TextureFormat::Rgba8UnormSrgb)
                    | tonemap
                    | filter
                    | Key::DEBAND_DITHER
                    | Key::SCREEN_SPACE_AMBIENT_OCCLUSION
                    | Key::BLEND_ALPHA;
                let mut expected: Vec<ShaderDefVal> = Vec::new();
                if !tonemap.is_empty() {
                    expected.extend([
                        "TONEMAP_IN_SHADER".into(),
                        ShaderDefVal::UInt("TONEMAPPING_LUT_TEXTURE_BINDING_INDEX".into(), 18),
                        ShaderDefVal::UInt("TONEMAPPING_LUT_SAMPLER_BINDING_INDEX".into(), 19),
                    ]);
                    expected.extend(method.map(ShaderDefVal::from));
                    expected.push("DEBAND_DITHER".into());
                }
                expected.extend(filter_def.map(ShaderDefVal::from));

                let forward = mesh_pipeline.specialize(key, &vertex_layout).unwrap();
                let deferred = deferred.specialize(key);
                assert!(forward.vertex.shader_defs.contains(&"MESH_PIPELINE".into()));
                assert!(
                    deferred
                        .vertex
                        .shader_defs
                        .contains(&"DEFERRED_LIGHTING_PIPELINE".into())
                );
                let ssao = "SCREEN_SPACE_AMBIENT_OCCLUSION".into();
                assert!(!forward.vertex.shader_defs.contains(&ssao));
                assert!(deferred.vertex.shader_defs.contains(&ssao));
                for descriptor in [forward, deferred] {
                    let fragment = descriptor.fragment.unwrap();
                    assert_eq!(descriptor.vertex.shader_defs, fragment.shader_defs);
                    for (name, enabled) in [
                        ("BLUE_NOISE_TEXTURE", cfg!(feature = "bluenoise_texture")),
                        ("DFG_LUT", cfg!(feature = "dfg_lut")),
                        ("AREA_LIGHT_LUTS", cfg!(feature = "area_light_luts")),
                        (
                            "PCSS_SAMPLERS_AVAILABLE",
                            cfg!(feature = "experimental_pbr_pcss"),
                        ),
                        ("MULTIPLE_LIGHT_PROBES_IN_ARRAY", true),
                        ("MULTIPLE_LIGHTMAPS_IN_ARRAY", true),
                        ("CLUSTERED_DECALS_ARE_USABLE", true),
                        ("LIGHT_TEXTURES", cfg!(feature = "pbr_light_textures")),
                    ] {
                        assert_eq!(fragment.shader_defs.contains(&name.into()), enabled);
                    }
                    let mapped: Vec<_> = fragment
                        .shader_defs
                        .into_iter()
                        .filter(|definition| {
                            let name = match definition {
                                ShaderDefVal::Bool(name, _)
                                | ShaderDefVal::Int(name, _)
                                | ShaderDefVal::UInt(name, _) => name,
                            };
                            name.starts_with("TONEMAP")
                                || name.starts_with("SHADOW_FILTER_METHOD_")
                                || name == "DEBAND_DITHER"
                        })
                        .collect();
                    assert_eq!(mapped, expected, "{key:?}");
                }
            }
        }
    }
}

pub fn init_deferred_lighting_layout(
    mut commands: Commands,
    mesh_pipeline: Res<MeshPipeline>,
    asset_server: Res<AssetServer>,
) {
    let layout = BindGroupLayoutDescriptor::new(
        "deferred_lighting_layout",
        &BindGroupLayoutEntries::single(
            ShaderStages::VERTEX_FRAGMENT,
            uniform_buffer::<PbrDeferredLightingDepthId>(false),
        ),
    );
    commands.insert_resource(DeferredLightingLayout {
        mesh_pipeline: mesh_pipeline.clone(),
        bind_group_layout_2: layout,
        deferred_lighting_shader: load_embedded_asset!(
            asset_server.as_ref(),
            "deferred_lighting.wesl"
        ),
    });
}

pub fn insert_deferred_lighting_pass_id_component(
    mut commands: Commands,
    views: Query<Entity, (With<DeferredPrepass>, Without<PbrDeferredLightingDepthId>)>,
) {
    for entity in views.iter() {
        commands
            .entity(entity)
            .insert(PbrDeferredLightingDepthId::default());
    }
}

pub fn prepare_deferred_lighting_pipelines(
    mut commands: Commands,
    pipeline_cache: Res<PipelineCache>,
    view_key_cache: Res<ViewKeyCache>,
    mut pipelines: ResMut<SpecializedRenderPipelines<DeferredLightingLayout>>,
    deferred_lighting_layout: Res<DeferredLightingLayout>,
    cameras: Query<
        (
            Entity,
            &ExtractedView,
            Has<DeferredPrepass>,
            Has<SkipDeferredLighting>,
        ),
        With<ExtractedCamera>,
    >,
) {
    for (entity, view, deferred_prepass, skip_deferred_lighting) in &cameras {
        // If there is no deferred prepass or we want to skip the deferred lighting pass,
        // remove the old pipeline if there was one. This handles the case in which a
        // view using deferred stops using it.
        if !deferred_prepass || skip_deferred_lighting {
            commands.entity(entity).remove::<DeferredLightingPipeline>();
            continue;
        }

        // The deferred lighting pass runs the same lighting code as the forward
        // pass, so it must be specialized with the same view key. Reusing
        // [`ViewKeyCache`] keeps the two in sync automatically.
        let Some(view_key) = view_key_cache.get(&view.retained_view_entity) else {
            continue;
        };

        let pipeline_id =
            pipelines.specialize(&pipeline_cache, &deferred_lighting_layout, *view_key);

        commands
            .entity(entity)
            .insert(DeferredLightingPipeline { pipeline_id });
    }
}

/// Component to skip running the deferred lighting pass in [`deferred_lighting`] for a specific view.
///
/// This works like [`crate::PbrPlugin::add_default_deferred_lighting_plugin`], but is per-view instead of global.
///
/// Useful for cases where you want to generate a gbuffer, but skip the built-in deferred lighting pass
/// to run your own custom lighting pass instead.
///
/// Insert this component in the render world only.
#[derive(Component, Clone, Copy, Default)]
pub struct SkipDeferredLighting;
