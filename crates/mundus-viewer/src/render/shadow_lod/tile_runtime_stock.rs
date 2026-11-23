//! Replace one complete physical C3 layer using a closed cooked tile cohort.

use super::{Optics, Upload, directional_pair};
use crate::render::shadow_lod::tile_receiver::ReceiverTable;
use bevy::{
    diagnostic::FrameCount,
    pbr::{
        EarlyShadowDepthReplacement, PreparedShadowOverlay, Shadow, ShadowOverlayTarget,
        StaticMeshInstanceBuffers, ViewShadowBindings,
    },
    prelude::*,
    render::{
        diagnostic::RawGpuPassSpans,
        render_phase::ViewBinnedRenderPhases,
        render_resource::{
            BindGroup, CommandEncoderDescriptor, RenderPipeline, Texture, TextureId, TextureView,
        },
        renderer::{RenderContext, RenderDevice, RenderQueue},
    },
};
use std::time::{Duration, Instant};

pub(super) struct StockResolve {
    pipeline: RenderPipeline,
    table: wgpu::Buffer,
    cascade: wgpu::Buffer,
    uploaded_table: Option<ReceiverTable>,
    uploaded_cascade: [u8; 80],
}

pub(super) fn init(device: Res<RenderDevice>, mut lane: ResMut<Optics>) {
    lane.stock_resolve = StockResolve::new(&device, u64::from(lane.policy.table_bytes.get()));
}

impl StockResolve {
    fn new(device: &RenderDevice, table_bytes: u64) -> Option<Self> {
        let device = device.wgpu_device();
        if table_bytes < ReceiverTable::disabled_storage().len() as u64
            || table_bytes % 16 != 0
            || table_bytes > u64::from(device.limits().max_storage_buffer_binding_size)
        {
            return None;
        }
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Mundus tiled C3 resolve"),
            source: wgpu::ShaderSource::Wgsl(include_str!("tile_stock_resolve.wgsl").into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Mundus tiled C3 resolve"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: Default::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[],
            }),
            multiview_mask: None,
            cache: None,
        });
        let create = |label, size, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        Some(Self {
            pipeline: pipeline.into(),
            table: create(
                "Mundus tiled C3 receiver table",
                table_bytes,
                wgpu::BufferUsages::STORAGE,
            ),
            cascade: create(
                "Mundus tiled C3 projection",
                80,
                wgpu::BufferUsages::UNIFORM,
            ),
            uploaded_table: None,
            uploaded_cascade: [0; 80],
        })
    }

    fn bind(
        &mut self,
        device: &RenderDevice,
        queue: &RenderQueue,
        table: ReceiverTable,
        depth: &TextureView,
        world_from_clip: Mat4,
        size: [u32; 2],
    ) -> (BindGroup, usize) {
        let mut cascade = [0; 80];
        for (word, value) in cascade
            .chunks_exact_mut(4)
            .zip(world_from_clip.to_cols_array())
        {
            word.copy_from_slice(&value.to_le_bytes());
        }
        cascade[64..68].copy_from_slice(&size[0].to_le_bytes());
        cascade[68..72].copy_from_slice(&size[1].to_le_bytes());
        let mut upload_bytes = 0;
        if self.uploaded_cascade != cascade {
            queue.write_buffer(&self.cascade, 0, &cascade);
            self.uploaded_cascade = cascade;
            upload_bytes += cascade.len();
        }
        if self
            .uploaded_table
            .as_ref()
            .is_none_or(|previous| previous.bytes() != table.bytes())
        {
            queue.write_buffer(&self.table, 0, table.bytes());
            upload_bytes += table.bytes().len();
            self.uploaded_table = Some(table);
        }
        let layout = self.pipeline.get_bind_group_layout(0);
        let bind_group = device
            .wgpu_device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Mundus tiled C3 inputs"),
                layout: &layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.cascade.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: self.table.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(depth),
                    },
                ],
            });
        (bind_group.into(), upload_bytes)
    }
}

#[derive(Component)]
pub(super) struct StockFrame {
    atlas: (u64, TextureId),
    submission: u64,
    pass: PreparedShadowOverlay,
    stock: Texture,
    inputs: BindGroup,
    tile_count: u32,
    deadline: Duration,
}

pub(super) fn prepare(world: &mut World, eye: Entity) {
    let outcome = world.resource_scope(|world, mut lane: Mut<Optics>| {
        world.resource_scope(|world, mut upload: Mut<Upload>| {
            prepare_frame(world, &mut lane, &mut upload, eye)
        })
    });
    match outcome {
        Ok(frame) => {
            let shadow = frame.pass.view().view;
            let mut lane = world.resource_mut::<Optics>();
            lane.rejected = None;
            lane.stock_view = Some(shadow);
            world
                .entity_mut(shadow)
                .insert((EarlyShadowDepthReplacement(record), frame));
        }
        Err(reason) => {
            let mut lane = world.resource_mut::<Optics>();
            if lane.rejected != Some(reason) {
                lane.rejected = Some(reason);
                info!(reason, "cooked sun C3 replacement kept stock");
            }
        }
    }
}

fn prepare_frame(
    world: &World,
    lane: &mut Optics,
    upload: &mut Upload,
    eye: Entity,
) -> Result<StockFrame, &'static str> {
    let started = Instant::now();
    let allowance = Duration::from_micros(u64::from(lane.policy.prepare_budget_us.get()));
    lane.capture_atlas = None;
    if upload.current_rays.is_none() || upload.current_rays != upload.projected_rays {
        return Err("sun direction does not match the current atlas");
    }
    let (Some(arena), Some(producer), Some(sun), Some(original)) = (
        upload.resident.as_ref(),
        upload.producer.as_mut(),
        upload.sun,
        upload.eye,
    ) else {
        return Err("physical caster arena or private atlas is pending");
    };
    let caster_depth = arena
        .caster_depth
        .ok_or("cooked caster depth is unavailable")?;
    let mask = if let Some(profile) = &lane.masked_profile {
        let claims = lane
            .masked_claims
            .as_ref()
            .ok_or("current masked caster membership is pending")?;
        Some((profile, claims))
    } else {
        if lane.claims.count() == 0 {
            return Err("opaque caster membership is pending");
        }
        None
    };
    let ([_, view], _) = directional_pair(world, eye, original, sun)?;
    if let Some((profile, _)) = mask
        && (view.size != profile.stock_size
            || view.clip_from_world != profile.stock_projection_bits
            || view.depth_bias != profile.stock_depth_bias_bits
            || view.normal_bias != profile.stock_normal_bias_bits)
    {
        return Err("current C3 differs from the qualified masked raster view");
    }
    let stock = &world
        .get::<ViewShadowBindings>(eye)
        .ok_or("stock shadow array is unavailable")?
        .directional_light_depth_texture;
    if view.stock_texture != stock.id() {
        return Err("prepared C3 does not own the stock layer");
    }
    let grid = arena
        .payloads
        .coverage()
        .grid()
        .ok_or("missing source grid")?;
    let clip_from_world = Mat4::from_cols_array(&view.clip_from_world.map(f32::from_bits));
    let (footprint, world_from_clip) = grid
        .stock_layer_footprint(clip_from_world, view.size, caster_depth)
        .ok_or("stock C3 texels or depth range do not match the cooked grid")?;
    let atlas = producer.identity();
    let tile_count =
        u32::try_from(footprint.tiles().count()).map_err(|_| "C3 footprint too large")?;
    let table_bytes = u64::from(lane.policy.table_bytes.get());
    let (depth, table) = producer
        .receiver(&footprint, arena, upload.submission, table_bytes as usize)
        .ok_or("physical C3 footprint has unpublished tiles")?;
    lane.capture_atlas = Some(atlas);

    let capture = world
        .resource::<ViewBinnedRenderPhases<Shadow>>()
        .get(&view.retained)
        .and_then(|phase| phase.prepared_direct_capture(view.frame))
        .ok_or("current direct C3 preparation receipt is unavailable")?;
    let remaining = || allowance.checked_sub(started.elapsed() + capture.elapsed());
    let models = world.resource::<StaticMeshInstanceBuffers>();
    let budget = remaining().ok_or("C3 preparation over budget")?;
    let pass = if let Some((_, claims)) = mask {
        PreparedShadowOverlay::prepare_masked_retained(
            world,
            view.view,
            atlas.0,
            budget,
            |entity| claims.contains(entity),
            |draw| claims.matches_draw(world, draw),
        )
    } else {
        PreparedShadowOverlay::prepare_retained(world, view.view, atlas.0, budget, |entity| {
            lane.claims.claim(models, entity)
        })
    }
    .ok_or("current C3 residual preparation failed")?;
    let census = pass.census();
    // All packed writers in the closed cohort must
    // correspond one-to-one to current stock instances certified for omission.
    if *pass.view() != view
        || pass.eligible_draw_count() == 0
        || census.excluded_instances != u64::from(arena.pose_count)
    {
        debug!(
            frame = view.frame,
            packed_instances = arena.pose_count,
            ?census,
            "cooked sun C3 caster cohort did not close"
        );
        return Err("tile writers do not equal the current stock exclusions");
    }
    let device = world.resource::<RenderDevice>();
    let queue = world.resource::<RenderQueue>();
    u64::from(upload.settings.gpu_bytes.get())
        .checked_sub(arena.body_bytes)
        .and_then(|available| available.checked_sub(producer.reserved_bytes()))
        .and_then(|available| available.checked_sub(table_bytes + 80))
        .ok_or("C3 resolve exceeds the arena limit")?;
    let resolve = lane
        .stock_resolve
        .as_mut()
        .ok_or("C3 resolve is unsupported")?;
    let (inputs, upload_bytes) =
        resolve.bind(device, queue, table, &depth, world_from_clip, view.size);
    if remaining().is_none() {
        return Err("C3 binding reached its preparation deadline");
    }
    debug!(
        frame = view.frame,
        ?atlas,
        table_bytes,
        upload_bytes,
        ?census,
        prepare_us = started.elapsed().as_micros() as u64,
        "prepared tiled C3 replacement"
    );
    Ok(StockFrame {
        atlas,
        submission: upload.submission,
        pass,
        stock: stock.clone(),
        inputs,
        tile_count,
        deadline: Duration::from_micros(u64::from(lane.policy.overlay_budget_us.get())),
    })
}

fn record(world: &World, shadow: Entity, ctx: &mut RenderContext) -> bool {
    let Some(frame) = world.get::<StockFrame>(shadow) else {
        return false;
    };
    let upload = world.resource::<Upload>();
    let view = frame.pass.view();
    if upload.submission != frame.submission
        || world.resource::<FrameCount>().0 != view.frame
        || upload.current_rays.is_none()
        || upload.current_rays != upload.projected_rays
        || upload.producer.as_ref().map(|producer| producer.identity()) != Some(frame.atlas)
    {
        return false;
    }
    let lane = world.resource::<Optics>();
    let Some(resolve) = lane.stock_resolve.as_ref() else {
        return false;
    };
    let started = Instant::now();
    let models = world.resource::<StaticMeshInstanceBuffers>();
    if !frame.pass.source_claims().all(|(entity, expected)| {
        started.elapsed() < frame.deadline && lane.claims.claim(models, entity) == Some(expected)
    }) {
        return false;
    }
    if !frame.pass.masked_draws().all(|draw| {
        started.elapsed() < frame.deadline
            && lane
                .masked_claims
                .as_ref()
                .is_some_and(|claims| claims.matches_draw(world, draw))
    }) {
        return false;
    }
    let device = ctx.render_device().clone();
    let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor {
        label: Some("Mundus tiled C3 replacement"),
    });
    let Some(cpu_budget) = frame.deadline.checked_sub(started.elapsed()) else {
        return false;
    };
    let (attempted, receipt) = frame.pass.stage_stock_replacement(
        world,
        &device,
        &mut encoder,
        ShadowOverlayTarget {
            texture: &frame.stock,
            atlas_generation: frame.atlas.0,
            cpu_budget,
            timestamps: None,
            resolve_rigid: lane.resolve_rigid,
        },
        |pass| {
            pass.set_render_pipeline(&resolve.pipeline);
            pass.set_bind_group(0, &frame.inputs, &[]);
            pass.draw(0..6, 0..frame.tile_count);
        },
        |_| {},
    );
    let receipt = match receipt {
        Ok(receipt) => receipt,
        Err(reason) => {
            debug!(
                frame = view.frame,
                ?reason,
                attempted,
                "discarded tiled C3 seed and residual"
            );
            return false;
        }
    };
    if lane.revoke_for_proof {
        debug!(
            frame = view.frame,
            attempted, "revoked tiled C3 seed and residual"
        );
        return false;
    }
    let recorder = world
        .contains_resource::<RawGpuPassSpans>()
        .then(|| ctx.diagnostic_recorder())
        .flatten();
    let span = recorder.as_ref().map(|r| {
        r.job_time_span(
            ctx.command_encoder(),
            "shadow_c3_tiled_replacement",
            frame.atlas.0,
        )
    });
    ctx.add_command_encoder(encoder);
    if let Some(span) = span {
        span.end(ctx.command_encoder());
    }
    let census = frame.pass.census();
    debug!(frame = view.frame, submission = frame.submission, ?frame.atlas,
        masked = lane.masked_profile.is_some(),
        stock = ?view.stock_texture, layer = view.layer, excluded_draws = receipt.excluded,
        excluded_instances = census.excluded_instances, excluded_indices = census.excluded_index_work,
        residual_draws = receipt.commands.draws, encode_us = started.elapsed().as_micros() as u64,
        "recorded tiled C3 stock replacement");
    true
}

#[cfg(test)]
#[test]
fn tiled_stock_seed_shader_validates() {
    use wgpu::naga::{
        front::wgsl,
        valid::{Capabilities, ValidationFlags, Validator},
    };

    let module = wgsl::parse_str(include_str!("tile_stock_resolve.wgsl")).unwrap();
    Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&module)
        .unwrap();
}
