//! Sparse replay of the exact stock tuple and the cooked tile raster.
mod stock;

use super::{Inspected, Pending, Receipt};
use crate::{
    Pilot,
    render::shadow_lod::{
        depth_probe::{MASK_VARIANTS, OAK_CASTER, SPRUCE_CASTER},
        tile_arena::MeshVariant,
        tile_payload::{CasterAlpha, CasterGeometry, CasterKey},
        tile_pipeline::depth_pipeline_with_primitive,
        tile_runtime::mask_fixture_arena,
        tile_upload::{ArenaMesh, CasterArena},
    },
    stream::{CookedShadowLease, Stream},
};
use bevy::{
    math::Affine3A,
    pbr::{
        ExtractedDirectionalLight, LightEntity, PairedShadowCards, Shadow, ShadowOverlayView,
        StaticMeshInstanceBuffers, StaticMeshInstances, StaticMeshShadowLods,
    },
    prelude::*,
    render::{
        MainWorld,
        render_phase::{Draw, DrawFunctions, TrackedRenderPass, ViewBinnedRenderPhases},
        render_resource::{
            Buffer, BufferInitDescriptor, BufferUsages, CachedRenderPipelineId, FragmentState,
            PipelineCache, RenderPipeline, Texture, TextureView,
        },
        renderer::{RenderDevice, RenderQueue},
        sync_world::MainEntity,
    },
    shader::Shader,
    tasks::AsyncComputeTaskPool,
};
use mundus_world::{PlacementPageId, PlacementPages};
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::HashMap,
    fs::OpenOptions,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

const READBACK_LIMIT: u64 = 112 << 20;
const GROUP_LIMIT: usize = 16;
const INSTANCE_LIMIT: usize = 512;
const OPAQUE_PIPELINE_LIMIT: usize = 24;

#[derive(Resource)]
pub(super) struct ControlPipelines {
    stock_only: bool,
    discard_shader: Option<Handle<Shader>>,
    variants: HashMap<CachedRenderPipelineId, Controls>,
}

struct Controls {
    opaque: CachedRenderPipelineId,
    all_discard: Option<CachedRenderPipelineId>,
}

pub(super) fn prepare_opaque_pipelines(world: &mut World) {
    world.resource_scope(|world, mut state: Mut<ControlPipelines>| {
        if state.stock_only && state.discard_shader.is_none() {
            let shader: Handle<Shader> =
                bevy::asset::uuid_handle!("c27b189d-3805-47d9-89fa-4d03020662c6");
            world.resource_mut::<PipelineCache>().set_shader(
                shader.id(),
                Shader::from_wgsl(
                    "@fragment fn fragment() { discard; }",
                    "mundus/shadow/mask_all_discard.wgsl",
                ),
            );
            state.discard_shader = Some(shader);
        }
        let candidate = world.resource::<crate::render::shadow_lod::Candidates>();
        let Some(view) = world
            .resource::<StaticMeshShadowLods>()
            .prepared_view()
            .and_then(|view| ShadowOverlayView::current(world, view))
        else {
            return;
        };
        let Some(phase) = world
            .resource::<ViewBinnedRenderPhases<Shadow>>()
            .get(&view.retained)
        else {
            return;
        };
        let cache = world.resource::<PipelineCache>();
        let cards = world.get_resource::<PairedShadowCards>();
        for (batch, bin) in phase.unbatchable_meshes.keys() {
            let Some(family) = candidate.assets.iter().find_map(|(slot, levels)| {
                let family = Family::from_mesh(candidate.policy.mesh_ids.get(*slot)?)?;
                levels
                    .iter()
                    .flatten()
                    .any(|(id, _)| id.untyped() == bin.asset_id)
                    .then_some(family)
            }) else {
                continue;
            };
            match family {
                Family::Spruce => state.schedule(cache, batch.pipeline),
                Family::Oak if !state.stock_only => {
                    if let Some(alternate) =
                        cards.and_then(|cards| cards.cached_variant(batch.pipeline))
                    {
                        state.schedule(cache, alternate);
                    }
                }
                Family::Oak => {}
            }
        }
    });
}

impl ControlPipelines {
    pub(super) fn new(stock_only: bool) -> Self {
        Self {
            stock_only,
            discard_shader: None,
            variants: HashMap::new(),
        }
    }

    fn schedule(&mut self, cache: &PipelineCache, id: CachedRenderPipelineId) {
        if self.variants.len() >= OPAQUE_PIPELINE_LIMIT
            || self.variants.contains_key(&id)
            || cache.get_render_pipeline(id).is_none()
        {
            return;
        }
        let source = cache.get_render_pipeline_descriptor(id);
        if !source.fragment.as_ref().is_some_and(|fragment| {
            fragment.targets.is_empty()
                && fragment.shader_defs.contains(&"MAY_DISCARD".into())
                && !fragment
                    .shader_defs
                    .contains(&"UNCLIPPED_DEPTH_ORTHO_EMULATION".into())
                && fragment
                    .shader
                    .path()
                    .is_some_and(|path| path.path().ends_with("bevy_pbr/render/pbr_prepass.wesl"))
        }) || source.multisample.alpha_to_coverage_enabled
        {
            return;
        }
        let mut opaque = source.clone();
        opaque.fragment = None;
        opaque.label = Some("stock masked caster opaque footprint".into());
        let all_discard = self.discard_shader.as_ref().map(|shader| {
            let mut control = source.clone();
            control.label = Some("stock masked caster all-discard control".into());
            control.fragment = Some(FragmentState {
                shader: shader.clone(),
                entry_point: Some("fragment".into()),
                ..default()
            });
            cache.queue_render_pipeline(control)
        });
        self.variants.insert(id, Controls {
            opaque: cache.queue_render_pipeline(opaque),
            all_discard,
        });
    }
}

#[derive(Default)]
pub(super) struct Cohort {
    draws: Vec<CohortDraw>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    instances: Reverse<usize>,
    page: PlacementPageId,
    first: usize,
}

struct CohortDraw {
    rank: Rank,
    item: Shadow,
    receipt: Receipt,
    stock_order: u32,
}

impl Cohort {
    /// The first eligible prepared stock item fixes the raster profile. Within
    /// that profile, keep the largest groups from distinct cooked pages and
    /// use page/ordinal order to break ties. No GPU output affects membership.
    pub(super) fn consider(
        &mut self,
        inputs: &CookedGroups,
        family: Family,
        item: Shadow,
        receipt: Receipt,
        stock_order: u32,
        stock_only: bool,
    ) {
        let Some(rank) = inputs.rank(family, &receipt) else {
            return;
        };
        if stock_only && !stock::matches_cohort(inputs, &receipt, rank, family) {
            return;
        }
        if self
            .draws
            .first()
            .is_some_and(|first| !same_profile(&first.receipt, &receipt))
        {
            return;
        }
        if let Some(previous) = self
            .draws
            .iter()
            .position(|draw| draw.rank.page == rank.page)
        {
            if self.draws[previous].rank <= rank {
                return;
            }
            self.draws.remove(previous);
        }
        let at = self.draws.partition_point(|draw| draw.rank < rank);
        if at < GROUP_LIMIT {
            self.draws.insert(
                at,
                CohortDraw {
                    rank,
                    item,
                    receipt,
                    stock_order,
                },
            );
            self.draws.truncate(GROUP_LIMIT);
        }
    }
}

fn same_profile(a: &Receipt, b: &Receipt) -> bool {
    a.draw.effective_mesh == b.draw.effective_mesh
        && a.draw.command == b.draw.command
        && a.draw.pipeline == b.draw.pipeline
        && a.draw.selected_pipeline == b.draw.selected_pipeline
        && a.draw.vertex_buffer == b.draw.vertex_buffer
        && a.draw.vertex_offset == b.draw.vertex_offset
        && a.draw.index_buffer == b.draw.index_buffer
        && a.draw.index_format == b.draw.index_format
        && a.draw.indices == b.draw.indices
        && a.draw.cutoff_bits == b.draw.cutoff_bits
        && a.tail.slot == b.tail.slot
        && a.tail.base_mip == b.tail.base_mip
        && a.tail.digest == b.tail.digest
        && a.tail.texture == b.tail.texture
        && a.sampler == b.sampler
}

#[derive(Clone, Copy)]
pub(super) enum Family {
    Spruce,
    Oak,
}

impl Family {
    pub(super) fn from_mesh(mesh: &str) -> Option<Self> {
        match mesh {
            SPRUCE_CASTER => Some(Self::Spruce),
            OAK_CASTER => Some(Self::Oak),
            _ => None,
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Spruce => "spruce.json",
            Self::Oak => "oak.json",
        }
    }
}

pub(super) struct CookedGroups {
    source: Arc<PlacementPages>,
    groups: HashMap<MainEntity, Group>,
}

struct Group {
    poses: Weak<[Affine3A]>,
    page: Option<(PlacementPageId, Weak<CookedShadowLease>)>,
    material: Option<AssetId<StandardMaterial>>,
    ordinals: Vec<usize>,
    valid: bool,
}

impl CookedGroups {
    pub(super) fn extract<'a>(
        main: &MainWorld,
        camera: Entity,
        groups: impl Iterator<Item = (Entity, &'a StaticMeshInstances)>,
    ) -> Option<Self> {
        let stream = main.resource::<Stream>();
        let space = &main.resource::<Pilot>().space;
        let (root, source) = stream.placement_page_source(space)?;
        if main.get::<GlobalTransform>(root)?.affine() != Affine3A::IDENTITY {
            return None;
        }
        let pages = stream.cooked_shadow_pages(space, root, source, camera)?;
        let mut groups: HashMap<MainEntity, Group> = groups
            .map(|(entity, group)| {
                (
                    entity.into(),
                    Group {
                        poses: group.pose_lifetime(),
                        page: None,
                        material: None,
                        ordinals: Vec::new(),
                        valid: true,
                    },
                )
            })
            .collect();
        let mut cursor = None;
        while let Some(id) = pages.next_page(cursor) {
            cursor = Some(id);
            let Some(page) = pages.ready_page(id) else {
                continue;
            };
            for index in 0.. {
                let Some(member) = page.member(index) else {
                    break;
                };
                let Some(group) = groups.get_mut(&member.entity.into()) else {
                    continue;
                };
                let (_, lease) = group.page.get_or_insert_with(|| (id, page.lease()));
                if *group.material.get_or_insert(member.material) != member.material
                    || group
                        .poses
                        .upgrade()
                        .is_none_or(|poses| poses.len() != member.num_members as usize)
                    || !lease.ptr_eq(&page.lease())
                    || group
                        .ordinals
                        .last()
                        .is_some_and(|&before| before >= member.ordinal)
                {
                    group.valid = false;
                    continue;
                }
                group.ordinals.push(member.ordinal);
            }
        }
        Some(Self {
            source: source.clone(),
            groups,
        })
    }

    fn rank(&self, family: Family, receipt: &Receipt) -> Option<Rank> {
        let draw = &receipt.draw;
        let group = self.groups.get(&draw.entity)?;
        let (page, lease) = group.page.as_ref()?;
        let variant = MASK_VARIANTS[family as usize];
        (receipt.paired == variant.paired_indices
            && receipt.mesh.level == variant.level
            && receipt.tail.tail.mip_count > 1
            && group.valid
            && group.material == Some(draw.material)
            && group.ordinals.len() == draw.instances.len()
            && draw.instances.len() <= INSTANCE_LIMIT
            && lease.strong_count() > 0)
            .then_some(Rank {
                instances: Reverse(draw.instances.len()),
                page: *page,
                first: *group.ordinals.first()?,
            })
    }

    fn arena_poses(
        &self,
        world: &World,
        arena: &CasterArena,
        receipt: &Receipt,
    ) -> Option<(PlacementPageId, Vec<u32>)> {
        let draw = &receipt.draw;
        let group = self.groups.get(&draw.entity)?;
        let (page, lease) = group.page.as_ref()?;
        let _lease = lease.upgrade()?;
        if !Arc::ptr_eq(&self.source, arena.source.placements())
            || !world
                .get_resource::<StaticMeshInstanceBuffers>()?
                .matches_cooked_poses(draw.entity, &group.poses)
        {
            return None;
        }
        let expected = CasterKey {
            geometry: CasterGeometry::Mesh(receipt.mesh.slot),
            alpha: CasterAlpha::Mask {
                cutoff: draw.cutoff_bits,
                texture: Some(receipt.tail.slot),
            },
        };
        let range = arena.pages.get(page)?;
        let packet = arena.payloads.current_payload(*page)?;
        let poses = group.poses.upgrade()?;
        let indices = group
            .ordinals
            .iter()
            .zip(poses.iter())
            .map(|(&ordinal, stock_pose)| {
                let (slot, caster, pose) = packet.caster_slot(ordinal)?;
                let authored = Affine3A::from_rotation_translation(
                    Quat::from_array(pose.rotation),
                    Vec3::from_array(pose.translation),
                );
                let index = range.start.checked_add(slot)?;
                (caster == expected && authored == *stock_pose && range.contains(&index))
                    .then_some(index)
            })
            .collect::<Option<Vec<_>>>()?;
        (indices.len() == draw.instances.len()).then_some((*page, indices))
    }
}

pub(super) fn run(world: &World, path: PathBuf, pending: &Pending, prepared: Option<&Inspected>) {
    if pending.stock_only {
        stock::run(world, path, pending, prepared);
        return;
    }
    for family in [Family::Spruce, Family::Oak] {
        let path = path.with_extension(family.suffix());
        let outcome = (|| {
            let prepared = prepared.ok_or("stock view or prepared phase missing")?;
            encode(
                world,
                &prepared.view,
                &prepared.cases[family as usize],
                pending,
                path.clone(),
            )
        })();
        if let Err(reason) = outcome {
            warn!(?path, reason, "c3_mask_d32 refused");
            write_report(
                &path,
                &serde_json::json!({ "accepted": false, "refused": reason }),
            );
        }
    }
}

fn encode(
    world: &World,
    view: &ShadowOverlayView,
    cohort: &Cohort,
    pending: &Pending,
    output: PathBuf,
) -> Result<(), &'static str> {
    let arena = mask_fixture_arena(world).ok_or("published shared arena missing")?;
    let cooked = pending
        .cooked
        .as_ref()
        .ok_or("no live cooked page source")?;
    let first = cohort
        .draws
        .first()
        .ok_or("no exact prepared draw with a live cooked group")?;
    let receipt = &first.receipt;
    let mut candidates = Vec::new();
    let mut instances = 0;
    for candidate in &cohort.draws {
        instances += candidate.receipt.draw.instances.len();
        if instances > INSTANCE_LIMIT {
            break;
        }
        candidates.push(candidate);
    }
    candidates.sort_unstable_by_key(|candidate| candidate.stock_order);
    let mut indices = Vec::new();
    let mut group_provenance = Vec::new();
    for candidate in &candidates {
        let (page, poses) = cooked
            .arena_poses(world, arena, &candidate.receipt)
            .ok_or("cooked page, material or ordered poses differ from stock")?;
        let ordinals = &cooked
            .groups
            .get(&candidate.receipt.draw.entity)
            .ok_or("stock group provenance missing")?
            .ordinals;
        group_provenance.push(serde_json::json!({
            "page": page, "placement_ordinals": ordinals, "pose_indices": poses,
            "replay": format!("{:?}", candidate.receipt.draw),
        }));
        indices.extend(poses);
    }
    let tail = &receipt.tail;
    let mip = tail.base_mip;
    let texture = arena
        .alpha_tail(tail.slot, mip, &tail.tail, tail.digest)
        .ok_or("published arena mip window does not match the streamed bytes")?;
    if texture.mip_level_count() != mip + tail.tail.mip_count
        || (texture.width() >> mip).max(1) != tail.tail.width
        || (texture.height() >> mip).max(1) != tail.tail.height
        || texture.format() != wgpu::TextureFormat::Rgba8UnormSrgb
    {
        return Err("arena alpha allocation differs from stock tail");
    }
    let device = world
        .get_resource::<RenderDevice>()
        .ok_or("render device missing")?;
    let queue = world
        .get_resource::<RenderQueue>()
        .ok_or("render queue missing")?;
    let draw = &receipt.draw;
    if draw.emulated_unclipped_depth {
        return Err("stock shadow uses shader depth clamp");
    }
    let cache = world
        .get_resource::<PipelineCache>()
        .ok_or("stock pipeline cache missing")?;
    let controls = world
        .get_resource::<ControlPipelines>()
        .and_then(|state| state.variants.get(&draw.selected_pipeline))
        .ok_or("stock opaque footprint pipeline was not requested")?;
    let opaque = cache
        .get_render_pipeline(controls.opaque)
        .ok_or("stock opaque footprint pipeline pending")?;
    let mesh = packed_mesh(arena, pending, receipt)?;
    let readback = DepthReadback::new(device, view.size, 6)?;
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("sparse masked caster depth comparison"),
    });
    let commands = world
        .get_resource::<DrawFunctions<Shadow>>()
        .ok_or("stock draw registry missing")?;
    {
        let mut commands = commands.write();
        commands.prepare(world);
        let stock = commands
            .get_mut(draw.command)
            .ok_or("stock draw command missing")?;
        let mut stock_order = None;
        for arm in [0, 1, 5] {
            let order = replay_stock(
                world,
                view,
                stock,
                &candidates,
                (arm == 5).then_some(opaque),
                TrackedRenderPass::new(device, depth_pass(&mut encoder, &readback.view)),
            )?;
            if *stock_order.get_or_insert(order) != order {
                return Err("stock tuples did not issue the same ordered direct geometry");
            }
            readback.copy(&mut encoder, arm);
        }
    }
    let pipeline = depth_pipeline_with_primitive(
        device.wgpu_device(),
        wgpu::PrimitiveState {
            front_face: draw.front_face,
            cull_mode: draw.cull_mode,
            unclipped_depth: draw.unclipped_depth,
            ..default()
        },
    );
    let projection = upload_words(device, view.clip_from_world, BufferUsages::UNIFORM);
    let count = indices.len() as u32;
    let pose_indices = upload_words(device, indices.iter().copied(), BufferUsages::STORAGE);
    let model = bind(
        device,
        &pipeline,
        0,
        [
            projection.as_entire_binding(),
            arena.affines.as_entire_binding(),
            pose_indices.as_entire_binding(),
        ],
    );
    let sampler = device.wgpu_device().create_sampler(&receipt.sampler);
    let wrong_mip = texture.mip_level_count() - 1;
    let cutoff = f32::from_bits(draw.cutoff_bits);
    for (arm, first_mip, cutoff, indices) in [
        (2, mip, cutoff, mesh.index_count),
        (3, wrong_mip, cutoff, mesh.index_count),
        (4, mip, cutoff, 3),
    ] {
        let image = texture.create_view(&wgpu::TextureViewDescriptor {
            base_mip_level: first_mip,
            mip_level_count: Some(texture.mip_level_count() - first_mip),
            ..default()
        });
        let params = upload_words(device, [cutoff.to_bits(), 0, 0, 0], BufferUsages::UNIFORM);
        let mask = bind(
            device,
            &pipeline,
            1,
            [
                params.as_entire_binding(),
                wgpu::BindingResource::TextureView(&image),
                wgpu::BindingResource::Sampler(&sampler),
            ],
        );
        let mut pass = depth_pass(&mut encoder, &readback.view);
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &model, &[]);
        pass.set_bind_group(1, &mask, &[]);
        pass.set_vertex_buffer(0, wgpu::Buffer::slice(&mesh.vertex, ..));
        pass.set_index_buffer(
            wgpu::Buffer::slice(&mesh.index, ..),
            wgpu::IndexFormat::Uint32,
        );
        pass.draw_indexed(0..indices, 0, 0..count);
        drop(pass);
        readback.copy(&mut encoder, arm);
    }
    let light = match world.get::<LightEntity>(view.view) {
        Some(LightEntity::Directional { light_entity, .. }) => {
            world.get::<ExtractedDirectionalLight>(*light_entity)
        }
        _ => None,
    }
    .ok_or("directional light receipt missing")?;
    let rays = (light.transform.rotation() * Vec3::NEG_Z).to_array();
    let elevation = (-rays[1]).asin().to_degrees();
    if std::env::var_os("MUNDUS_C3_MASK_D32_FIVE_DEGREES").as_deref() == Some("1".as_ref())
        && (elevation - 5.).abs() > 1e-4
    {
        return Err("capture did not reach the five-degree light");
    }
    let meta = serde_json::json!({
        "flight_row": pending.row, "frame": view.frame, "layer": view.layer, "size": view.size,
        "clip_from_world": view.clip_from_world, "sun": rays, "sun_elevation": elevation, "pose_indices": indices,
        "stock_only_cohort": group_provenance, "cohort_limits": [GROUP_LIMIT, INSTANCE_LIMIT],
        "opaque_pipeline": format!("{:?}", opaque.id()), "stock_opaque_arm": 5,
        "packed_source": blake3::Hash::from_bytes(arena.source.packed_digest()).to_hex().as_str(),
        "mesh": receipt.mesh.asset, "lod": receipt.mesh.level, "mesh_bytes": [receipt.mesh.bytes.start, receipt.mesh.bytes.end],
        "replay": format!("{draw:?}"), "base_mip": mip, "wrong_mip": wrong_mip,
        "wrong_range_indices": [0, 3], "effective_index_count": mesh.index_count,
        "arena_mesh": [format!("{:?}", mesh.vertex.id()), format!("{:?}", mesh.index.id())],
        "arena_alpha": format!("{:?}", texture.id()),
        "arena_paired_index_digest": mesh.paired_index_digest.map(|digest| digest.to_hex().to_string()),
        "tail_digest": tail.digest.to_hex().as_str(),
    });
    let buffer = readback.buffer.clone();
    let (plane, stride, row_bytes) = (readback.plane, readback.stride, readback.row_bytes);
    encoder.map_buffer_on_submit(&readback.buffer, wgpu::MapMode::Read, .., move |result| {
        AsyncComputeTaskPool::get().spawn(async move {
            let result = result.map_err(|error| error.to_string())
                .and_then(|()| compare_planes(&buffer, plane, stride, row_bytes));
            match result {
                Ok(metrics) => {
                    let stock_qualified = metrics.stock_repeat.different == 0
                        && metrics.stock_written > 0
                        && metrics.alpha_holes > 0
                        && metrics.stock_without_opaque == 0;
                    let accepted = stock_qualified
                        && metrics.packed.different == 0
                        && metrics.wrong_mip.coverage > 0
                        && metrics.wrong_range.different > 0;
                    info!(?output, accepted, "c3_mask_d32 compared");
                    write_report(&output, &serde_json::json!({ "accepted": accepted, "stock_qualified": stock_qualified, "inputs": meta, "d32": metrics }));
                }
                Err(error) => write_report(&output, &serde_json::json!({ "accepted": false, "refused": error, "inputs": meta })),
            }
        }).detach();
    });
    queue.submit([encoder.finish()]);
    Ok(())
}

fn packed_mesh<'a>(
    arena: &'a CasterArena,
    pending: &Pending,
    receipt: &Receipt,
) -> Result<&'a ArenaMesh, &'static str> {
    let slot = receipt.mesh.slot;
    let level = receipt.mesh.level;
    let mesh = arena
        .mesh(MeshVariant {
            slot,
            level,
            paired_indices: receipt.paired,
        })
        .ok_or("resolved mesh tier and winding are not resident in the caster arena")?;
    if mesh.vertex.size() != u64::from(receipt.draw.vertex_count) * 20
        || mesh.index_count as usize != receipt.draw.indices.len()
        || mesh.index_count <= 3
    {
        return Err("packed mesh and resolved index range differ");
    }
    let expected_pair = if receipt.paired {
        let (id, indices) = pending
            .paired
            .as_ref()
            .ok_or("paired index source missing")?;
        if *id != receipt.draw.effective_mesh {
            return Err("paired indices no longer belong to the stock draw");
        }
        Some(crate::geometry::paired_cards::index_digest(indices))
    } else {
        None
    };
    if mesh.paired_index_digest != expected_pair {
        return Err("arena paired indices differ from the stock draw");
    }
    Ok(mesh)
}

fn replay_stock<'w>(
    world: &'w World,
    view: &ShadowOverlayView,
    stock: &mut dyn Draw<Shadow>,
    candidates: &[&CohortDraw],
    pipeline: Option<&'w RenderPipeline>,
    mut pass: TrackedRenderPass<'w>,
) -> Result<u64, &'static str> {
    let draw = &candidates.first().ok_or("empty stock cohort")?.receipt.draw;
    pass.start_draw_census();
    let expected_pipeline = if let Some(pipeline) = pipeline {
        pass.override_render_pipeline(draw.pipeline, pipeline);
        pipeline.id()
    } else {
        draw.pipeline
    };
    for candidate in candidates {
        if candidate.receipt.draw.command != draw.command
            || candidate.receipt.draw.pipeline != draw.pipeline
        {
            return Err("stock cohort varied its command or physical pipeline");
        }
        stock
            .draw(world, &mut pass, view.view, &candidate.item)
            .map_err(|_| "stock draw failed")?;
        if !pass.is_render_pipeline_set(expected_pipeline) {
            return Err("stock replay selected a different physical pipeline");
        }
    }
    let counts = pass.end_draw_census().ok_or("missing stock draw census")?;
    if counts.direct_draws != candidates.len() as u64
        || counts.draws != counts.direct_draws
        || counts.raw_accesses != 0
    {
        return Err("stock replay did not issue the planned direct draws");
    }
    Ok(counts.direct_order)
}

struct DepthReadback {
    target: Texture,
    view: TextureView,
    buffer: Buffer,
    extent: wgpu::Extent3d,
    plane: usize,
    stride: usize,
    row_bytes: usize,
}

impl DepthReadback {
    fn new(device: &RenderDevice, [width, height]: [u32; 2], arms: u64) -> Result<Self, &'static str> {
        let row_bytes = width.checked_mul(4).ok_or("invalid depth width")?;
        let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let stride = row_bytes
            .div_ceil(alignment)
            .checked_mul(alignment)
            .ok_or("invalid depth row stride")?;
        let plane = u64::from(stride) * u64::from(height);
        let total = plane
            .checked_mul(arms)
            .filter(|bytes| *bytes <= READBACK_LIMIT && *bytes <= device.limits().max_buffer_size)
            .ok_or("depth comparison exceeds the staging allowance")?;
        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("isolated masked caster D32"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&default());
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("masked caster D32 readback"),
            size: total,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self {
            target,
            view,
            buffer,
            extent,
            plane: plane as usize,
            stride: stride as usize,
            row_bytes: row_bytes as usize,
        })
    }

    fn copy(&self, encoder: &mut wgpu::CommandEncoder, arm: u64) {
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::DepthOnly,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: arm * self.plane as u64,
                    bytes_per_row: Some(self.stride as u32),
                    rows_per_image: Some(self.extent.height),
                },
            },
            self.extent,
        );
    }
}

fn depth_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("isolated masked caster depth"),
        color_attachments: &[],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Clear(0.),
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        ..default()
    })
}

fn upload(device: &RenderDevice, bytes: &[u8], usage: BufferUsages) -> Buffer {
    device.create_buffer_with_data(&BufferInitDescriptor {
        label: Some("masked caster fixture input"),
        contents: bytes,
        usage,
    })
}

fn upload_words(
    device: &RenderDevice,
    words: impl IntoIterator<Item = u32>,
    usage: BufferUsages,
) -> Buffer {
    let bytes = words
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    upload(device, &bytes, usage)
}

fn bind<const N: usize>(
    device: &RenderDevice,
    pipeline: &wgpu::RenderPipeline,
    index: u32,
    entries: [wgpu::BindingResource; N],
) -> wgpu::BindGroup {
    let entries = entries
        .into_iter()
        .enumerate()
        .map(|(index, resource)| wgpu::BindGroupEntry {
            binding: index as u32,
            resource,
        })
        .collect::<Vec<_>>();
    device
        .wgpu_device()
        .create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("masked caster fixture"),
            layout: &pipeline.get_bind_group_layout(index),
            entries: &entries,
        })
}

#[derive(Default, Serialize)]
struct Delta {
    different: u64,
    nearer: u64,
    farther: u64,
    coverage: u64,
    max_ulp: u32,
}

impl Delta {
    fn record(&mut self, stock: u32, candidate: u32) {
        self.different += u64::from(stock != candidate);
        self.nearer += u64::from(candidate > stock);
        self.farther += u64::from(candidate < stock);
        self.coverage += u64::from((stock == 0) != (candidate == 0));
        self.max_ulp = self.max_ulp.max(stock.abs_diff(candidate));
    }
}

#[derive(Default, Serialize)]
struct Metrics {
    stock_repeat: Delta,
    packed: Delta,
    wrong_mip: Delta,
    wrong_range: Delta,
    stock_written: u64,
    stock_opaque_written: u64,
    stock_without_opaque: u64,
    alpha_holes: u64,
    raw_digests: [String; 6],
}

fn compare_planes(
    buffer: &Buffer,
    plane: usize,
    stride: usize,
    row_bytes: usize,
) -> Result<Metrics, String> {
    let bytes = buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|error| error.to_string())?;
    let mut metrics = Metrics::default();
    metrics.raw_digests = std::array::from_fn(|arm| {
        blake3::hash(&bytes[arm * plane..(arm + 1) * plane])
            .to_hex()
            .to_string()
    });
    for row in (0..plane).step_by(stride) {
        for offset in (row..row + row_bytes).step_by(4) {
            let [stock, repeat, packed, wrong_mip, wrong_range, opaque] =
                std::array::from_fn(|arm| {
                    let start = arm * plane + offset;
                    u32::from_le_bytes(bytes[start..start + 4].try_into().unwrap())
                });
            metrics.stock_repeat.record(stock, repeat);
            metrics.packed.record(stock, packed);
            metrics.wrong_mip.record(packed, wrong_mip);
            metrics.wrong_range.record(packed, wrong_range);
            metrics.stock_written += u64::from(stock != 0);
            metrics.stock_opaque_written += u64::from(opaque != 0);
            metrics.stock_without_opaque += u64::from(stock != 0 && opaque == 0);
            metrics.alpha_holes += u64::from(stock == 0 && opaque != 0);
        }
    }
    drop(bytes);
    buffer.unmap();
    Ok(metrics)
}

fn write_report(path: &Path, report: &serde_json::Value) {
    let write = || -> std::io::Result<()> {
        let mut output =
            BufWriter::new(OpenOptions::new().write(true).create_new(true).open(path)?);
        serde_json::to_writer_pretty(&mut output, report)?;
        output.flush()
    };
    if let Err(error) = write() {
        error!(?path, %error, "c3_mask_d32 report failed");
    }
}
