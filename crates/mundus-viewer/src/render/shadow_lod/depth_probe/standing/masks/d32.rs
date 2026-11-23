//! Sparse replay of the exact stock tuple and the cooked tile raster.
use super::{Inspected, Pending, Receipt};
use crate::{
    Pilot,
    render::shadow_lod::{
        tile_arena::pack_mesh,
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
        ExtractedDirectionalLight, LightEntity, Shadow, ShadowOverlayView,
        StaticMeshInstanceBuffers, StaticMeshInstances,
    },
    prelude::*,
    render::{
        MainWorld,
        render_phase::{DrawFunctions, TrackedRenderPass},
        render_resource::{Buffer, BufferInitDescriptor, BufferUsages},
        renderer::{RenderDevice, RenderQueue},
        sync_world::MainEntity,
    },
    tasks::AsyncComputeTaskPool,
};
use mundus_world::{PlacementPageId, PlacementPages};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

const SOURCE_READ_LIMIT: u64 = 8 << 20;
const READBACK_LIMIT: u64 = 112 << 20;

#[derive(Clone, Copy)]
pub(super) enum Family {
    Spruce,
    Oak,
}

impl Family {
    pub(super) fn from_mesh(mesh: &str) -> Option<Self> {
        match mesh {
            "coast-spruce-crown" => Some(Self::Spruce),
            "valley-oak-crown" => Some(Self::Oak),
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

    pub(super) fn contains(&self, family: Family, receipt: &Receipt) -> bool {
        let draw = &receipt.draw;
        receipt.paired == matches!(family, Family::Oak)
            && self.groups.get(&draw.entity).is_some_and(|group| {
                group.valid
                    && group.material == Some(draw.material)
                    && group.ordinals.len() == draw.instances.len()
                    && group
                        .page
                        .as_ref()
                        .is_some_and(|(_, lease)| lease.strong_count() > 0)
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
    for family in [Family::Spruce, Family::Oak] {
        let path = path.with_extension(family.suffix());
        let outcome = (|| {
            let prepared = prepared.ok_or("stock view or prepared phase missing")?;
            let (item, receipt) = prepared.cases[family as usize]
                .as_ref()
                .ok_or("no exact prepared draw with a live cooked group")?;
            encode(world, &prepared.view, item, receipt, pending, path.clone())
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
    item: &Shadow,
    receipt: &Receipt,
    pending: &Pending,
    output: PathBuf,
) -> Result<(), &'static str> {
    let arena = mask_fixture_arena(world).ok_or("published shared arena missing")?;
    let (page, indices) = pending
        .cooked
        .as_ref()
        .and_then(|cooked| cooked.arena_poses(world, arena, receipt))
        .ok_or("cooked page, material or ordered poses differ from stock")?;
    let texture = arena
        .alpha
        .get(&receipt.tail.slot)
        .ok_or("arena alpha missing")?;
    let tail = &receipt.tail;
    let mip = tail.base_mip;
    if texture.mip_level_count() != mip + tail.tail.mip_count
        || (texture.width() >> mip).max(1) != tail.tail.width
        || (texture.height() >> mip).max(1) != tail.tail.height
        || texture.format() != wgpu::TextureFormat::Rgba8UnormSrgb
    {
        return Err("arena alpha allocation differs from stock tail");
    }
    let bytes = arena
        .source
        .read_alpha_tail(tail.slot, mip, SOURCE_READ_LIMIT)
        .map_err(|_| "could not verify the exact cooked mip tail")?;
    if blake3::hash(&bytes.bytes) != tail.digest {
        return Err("packed and streamed alpha byte digests differ");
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
    let mesh = packed_mesh(device, arena, pending, receipt)?;
    let [width, height] = view.size;
    let row_bytes = width.checked_mul(4).ok_or("invalid depth width")?;
    let stride = row_bytes
        .div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        .checked_mul(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        .ok_or("invalid depth row stride")?;
    let plane = u64::from(stride) * u64::from(height);
    const ARMS: u64 = 6;
    let extent = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let total = plane
        .checked_mul(ARMS)
        .filter(|bytes| *bytes <= READBACK_LIMIT && *bytes <= device.limits().max_buffer_size)
        .ok_or("depth comparison exceeds the staging allowance")?;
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
    let target_view = target.create_view(&default());
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("masked caster D32 readback"),
        size: total,
        usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("sparse masked caster depth comparison"),
    });
    let copy = |encoder: &mut wgpu::CommandEncoder, arm| {
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::DepthOnly,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: arm * plane,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(height),
                },
            },
            extent,
        );
    };
    let commands = world
        .get_resource::<DrawFunctions<Shadow>>()
        .ok_or("stock draw registry missing")?;
    {
        let mut commands = commands.write();
        commands.prepare(world);
        let stock = commands
            .get_mut(draw.command)
            .ok_or("stock draw command missing")?;
        for arm in 0..2 {
            let mut pass = TrackedRenderPass::new(device, depth_pass(&mut encoder, &target_view));
            pass.start_draw_census();
            stock
                .draw(world, &mut pass, view.view, item)
                .map_err(|_| "stock draw failed")?;
            if pass
                .end_draw_census()
                .is_none_or(|counts| counts.direct_draws != 1 || counts.draws != 1)
            {
                return Err("stock tuple did not issue exactly one direct draw");
            }
            drop(pass);
            copy(&mut encoder, arm);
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
    let wrong_mip = if mip + 1 < texture.mip_level_count() {
        texture.mip_level_count() - 1
    } else {
        0
    };
    let cutoff = f32::from_bits(draw.cutoff_bits);
    for (arm, first_mip, cutoff, indices) in [
        (2, mip, cutoff, mesh.index_count),
        (3, wrong_mip, cutoff, mesh.index_count),
        (4, mip, cutoff, 3),
        (5, mip, -1., mesh.index_count),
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
        let mut pass = depth_pass(&mut encoder, &target_view);
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &model, &[]);
        pass.set_bind_group(1, &mask, &[]);
        pass.set_vertex_buffer(0, wgpu::Buffer::slice(&mesh.vertex, ..));
        pass.set_index_buffer(wgpu::Buffer::slice(&mesh.index, ..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..indices, 0, 0..count);
        drop(pass);
        copy(&mut encoder, arm);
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
        "clip_from_world": view.clip_from_world, "sun": rays, "sun_elevation": elevation, "page": page, "pose_indices": indices,
        "packed_source": blake3::Hash::from_bytes(arena.source.packed_digest()).to_hex().as_str(),
        "mesh": receipt.mesh.asset, "lod": receipt.mesh.level, "mesh_bytes": [receipt.mesh.bytes.start, receipt.mesh.bytes.end],
        "replay": format!("{draw:?}"), "base_mip": mip, "wrong_mip": wrong_mip,
        "tail_digest": tail.digest.to_hex().as_str(),
    });
    let buffer = readback.clone();
    encoder.map_buffer_on_submit(&readback, wgpu::MapMode::Read, .., move |result| {
        AsyncComputeTaskPool::get().spawn(async move {
            let result = result.map_err(|error| error.to_string())
                .and_then(|()| compare_planes(&buffer, plane as usize, stride as usize, row_bytes as usize));
            match result {
                Ok(metrics) => {
                    let accepted = metrics.stock_repeat.different == 0
                        && metrics.packed.different == 0
                        && metrics.stock_written > 0
                        && metrics.alpha_holes > 0
                        && metrics.wrong_mip.different > 0
                        && metrics.wrong_range.different > 0;
                    info!(?output, accepted, "c3_mask_d32 compared");
                    write_report(&output, &serde_json::json!({ "accepted": accepted, "inputs": meta, "d32": metrics }));
                }
                Err(error) => write_report(&output, &serde_json::json!({ "accepted": false, "refused": error, "inputs": meta })),
            }
        }).detach();
    });
    queue.submit([encoder.finish()]);
    Ok(())
}

fn packed_mesh(
    device: &RenderDevice,
    arena: &CasterArena,
    pending: &Pending,
    receipt: &Receipt,
) -> Result<ArenaMesh, &'static str> {
    let slot = receipt.mesh.slot;
    let level = receipt.mesh.level;
    if level == 0 && !receipt.paired {
        let mesh = arena
            .meshes
            .get(&slot)
            .ok_or("full-detail arena mesh missing")?;
        return Ok(ArenaMesh {
            vertex: mesh.vertex.clone(),
            index: mesh.index.clone(),
            index_count: mesh.index_count,
        });
    }
    let mut geometry = arena
        .source
        .read_mesh_level(slot, level, SOURCE_READ_LIMIT)
        .map_err(|_| "resolved mesh tier is unavailable in the packed source")?;
    if receipt.paired {
        let (_, indices) = pending
            .paired
            .as_ref()
            .ok_or("paired index source missing")?;
        geometry.indices = indices.to_vec();
    }
    if geometry.vertices.len() != receipt.draw.vertex_count as usize
        || geometry.indices.len() != receipt.draw.indices.len()
        || geometry.indices.len() <= 3
    {
        return Err("packed mesh and resolved index range differ");
    }
    let packet = pack_mesh(geometry);
    Ok(ArenaMesh {
        vertex: upload(device, &packet.vertex, BufferUsages::VERTEX),
        index: upload(device, &packet.index, BufferUsages::INDEX),
        index_count: packet.index_count,
    })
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
