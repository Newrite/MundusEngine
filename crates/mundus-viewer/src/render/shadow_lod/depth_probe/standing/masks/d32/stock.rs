//! One preregistered stock-only spruce footprint at the standing Coastal hold.
use super::{
    ControlPipelines, CookedGroups, Delta, DepthReadback, DrawFunctions, Family, Inspected,
    Pending, PlacementPageId, Rank, Receipt, RenderDevice, RenderQueue, Shadow,
    StaticMeshInstanceBuffers, TrackedRenderPass, depth_pass, replay_stock, write_report,
};
use bevy::{
    pbr::{ExtractedDirectionalLight, LightEntity},
    prelude::*,
    render::render_resource::{Buffer, PipelineCache},
    tasks::AsyncComputeTaskPool,
};
use serde::Serialize;
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};

struct CohortGroup {
    page: PlacementPageId,
    digest: &'static str,
    ordinals: [usize; 31],
}

const GROUPS: [CohortGroup; 2] = [
    CohortGroup {
        page: PlacementPageId {
            cell: [35, 19],
            shard: 0,
        },
        digest: "8cc644a31424b6175616390bac991fff950d685b44a24b4011824d27d07cafc5",
        ordinals: [
            46, 84, 96, 100, 104, 108, 112, 142, 148, 168, 190, 222, 232, 240, 292, 314, 316, 320,
            322, 324, 338, 358, 366, 412, 432, 446, 450, 468, 472, 484, 502,
        ],
    },
    CohortGroup {
        page: PlacementPageId {
            cell: [36, 21],
            shard: 0,
        },
        digest: "348a01702d1601f308c9a362ed1d0b463ff82a10da73cd4728d3a5fdf110a20a",
        ordinals: [
            6, 30, 110, 118, 162, 168, 190, 194, 210, 212, 214, 218, 228, 238, 254, 260, 268, 276,
            294, 296, 308, 334, 386, 392, 416, 418, 426, 432, 438, 466, 480,
        ],
    },
];
const ARMS: [&str; 5] = [
    "stock-a",
    "stock-a-repeat",
    "opaque",
    "all-discard",
    "range-a-only",
];
const TEXEL_METERS: f32 = 1.25732421875;

pub(super) fn matches_cohort(
    inputs: &CookedGroups,
    receipt: &Receipt,
    rank: Rank,
    family: Family,
) -> bool {
    matches!(family, Family::Spruce)
        && GROUPS.iter().any(|wanted| {
            wanted.page == rank.page
                && inputs.groups[&receipt.draw.entity].ordinals.as_slice() == wanted.ordinals
        })
}

pub(super) fn run(world: &World, stem: PathBuf, pending: &Pending, prepared: Option<&Inspected>) {
    let output = stem.with_extension("spruce-stock.json");
    if let Err(reason) = encode(world, pending, prepared, output.clone()) {
        warn!(?output, reason, "c3_mask_stock_d32 refused");
        write_report(
            &output,
            &serde_json::json!({ "accepted": false, "refused": reason }),
        );
    }
}

fn encode(
    world: &World,
    pending: &Pending,
    prepared: Option<&Inspected>,
    output: PathBuf,
) -> Result<(), &'static str> {
    let prepared = prepared.ok_or("stock view or prepared phase missing")?;
    let view = &prepared.view;
    let cooked = pending
        .cooked
        .as_ref()
        .ok_or("live cooked page source missing")?;
    let mut candidates = prepared.cases[Family::Spruce as usize]
        .draws
        .iter()
        .collect::<Vec<_>>();
    candidates.sort_unstable_by_key(|candidate| candidate.stock_order);
    if candidates.len() != GROUPS.len() {
        return Err("both pinned spruce groups did not reach the same prepared raster profile");
    }
    let receipt = &candidates[0].receipt;
    let draw = &receipt.draw;
    if receipt.asset != super::SPRUCE_CASTER
        || receipt.mesh.bytes != (129600..161280)
        || draw.indices.len() != 912
        || draw.cutoff_bits != 0.45f32.to_bits()
        || draw.emulated_unclipped_depth
        || receipt.tail.base_mip > 6
    {
        return Err("prepared spruce mesh or alpha evidence differs from the sealed profile");
    }
    let camera = pending.camera.as_ref().ok_or("stock camera pose missing")?;
    let expected_camera = Quat::from_xyzw(-0.024677671, 0.70667607, 0.024677671, 0.70667607);
    let Some(LightEntity::Directional { light_entity, .. }) = world.get(view.view) else {
        return Err("directional producer missing");
    };
    let light = world
        .get::<ExtractedDirectionalLight>(*light_entity)
        .ok_or("extracted directional light missing")?;
    let rays = light.transform.rotation() * Vec3::NEG_Z;
    let clip = Mat4::from_cols_array(&view.clip_from_world.map(f32::from_bits));
    let texel = 2. / (view.size[0] as f32 * clip.row(0).truncate().length());
    if view.size != [2048, 2048]
        || (texel - TEXEL_METERS).abs() > 0.001
        || camera.translation.distance(Vec3::new(10016., 250., 5152.)) > 0.01
        || camera.rotation.dot(expected_camera).abs() < 0.999999
        || rays.distance(Vec3::new(0.76, -0.37, 0.53).normalize()) > 0.0001
    {
        return Err("camera, authored sun or stock C3 projection differs from the planned hold");
    }

    let models = world
        .get_resource::<StaticMeshInstanceBuffers>()
        .ok_or("stock model buffers missing")?;
    let mut groups = Vec::new();
    for candidate in &candidates {
        let receipt = &candidate.receipt;
        let group = &cooked.groups[&receipt.draw.entity];
        let (page, lease) = group
            .page
            .as_ref()
            .ok_or("stock group lost its cooked page")?;
        let _lease = lease.upgrade().ok_or("cooked page lease expired")?;
        let source = cooked.source.pages();
        let descriptor = source
            .binary_search_by_key(page, |page| page.id)
            .ok()
            .map(|index| &source[index])
            .ok_or("cooked page descriptor missing")?;
        let pinned = GROUPS
            .iter()
            .find(|group| group.page == *page)
            .ok_or("unexpected cooked page")?;
        if descriptor.payload_digest() != pinned.digest
            || group.ordinals.as_slice() != pinned.ordinals
            || !models.matches_cooked_poses(receipt.draw.entity, &group.poses)
        {
            return Err("cooked page digest, ordinals or stock model owner differ");
        }
        let poses = group.poses.upgrade().ok_or("stock transforms expired")?;
        groups.push(serde_json::json!({
            "page": page,
            "page_digest": descriptor.payload_digest(),
            "placement_ordinals": group.ordinals,
            "world_from_local_columns_bits": poses.iter().map(|pose| pose.to_cols_array().map(f32::to_bits)).collect::<Vec<_>>(),
            "stock_phase_order": candidate.stock_order,
            "draw": format!("{:?}", receipt.draw),
        }));
    }

    let device = world
        .get_resource::<RenderDevice>()
        .ok_or("render device missing")?;
    let queue = world
        .get_resource::<RenderQueue>()
        .ok_or("render queue missing")?;
    let cache = world
        .get_resource::<PipelineCache>()
        .ok_or("stock pipeline cache missing")?;
    let controls = world
        .get_resource::<ControlPipelines>()
        .and_then(|state| state.variants.get(&draw.selected_pipeline))
        .ok_or("stock control pipelines were not requested")?;
    let opaque = cache
        .get_render_pipeline(controls.opaque)
        .ok_or("opaque control pipeline pending")?;
    let discard = controls
        .all_discard
        .and_then(|id| cache.get_render_pipeline(id))
        .ok_or("all-discard control pipeline pending")?;

    let readback = DepthReadback::new(device, view.size, ARMS.len() as u64)?;
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("stock-only spruce D32 controls"),
    });
    let commands = world
        .get_resource::<DrawFunctions<Shadow>>()
        .ok_or("stock draw registry missing")?;
    let mut full_order = None;
    let retained = [*candidates
        .iter()
        .find(|candidate| candidate.rank.page == GROUPS[0].page)
        .ok_or("first spruce group missing")?];
    {
        let mut commands = commands.write();
        commands.prepare(world);
        let stock = commands
            .get_mut(draw.command)
            .ok_or("stock draw command missing")?;
        for (arm, (pipeline, cohort)) in [
            (None, candidates.as_slice()),
            (None, candidates.as_slice()),
            (Some(opaque), candidates.as_slice()),
            (Some(discard), candidates.as_slice()),
            (None, retained.as_slice()),
        ]
        .into_iter()
        .enumerate()
        {
            let order = replay_stock(
                world,
                view,
                stock,
                cohort,
                pipeline,
                TrackedRenderPass::new(device, depth_pass(&mut encoder, &readback.view)),
            )?;
            if arm < 4 && *full_order.get_or_insert(order) != order {
                return Err(
                    "stock, opaque and all-discard controls issued different ordered draws",
                );
            }
            readback.copy(&mut encoder, arm as u64);
        }
    }

    let inputs = serde_json::json!({
        "mode": "stock-only",
        "flight_row": pending.row,
        "mesh_frame": pending.mesh_frame,
        "render_frame": view.frame,
        "stock_cascade": format!("{view:?}"),
        "layer": view.layer,
        "size": view.size,
        "clip_from_world_columns_bits": view.clip_from_world,
        "texel_meters": texel,
        "camera_translation": camera.translation.to_array(),
        "camera_rotation": camera.rotation.to_array(),
        "sun": rays.to_array(),
        "mesh_asset": receipt.mesh.asset,
        "mesh_key": receipt.mesh.key,
        "mesh_level": receipt.mesh.level,
        "mesh_bytes": [receipt.mesh.bytes.start, receipt.mesh.bytes.end],
        "texture_asset": receipt.asset,
        "texture_slot": receipt.tail.slot,
        "image": format!("{:?}", receipt.tail.image),
        "gpu_texture": format!("{:?}", receipt.tail.texture),
        "base_mip": receipt.tail.base_mip,
        "mip_size": [receipt.tail.tail.width, receipt.tail.tail.height],
        "mip_count": receipt.tail.tail.mip_count,
        "mip_byte_range": [receipt.tail.tail.range.start, receipt.tail.tail.range.end],
        "mip_digest": receipt.tail.digest.to_hex().as_str(),
        "sampler": format!("{:?}", receipt.sampler),
        "uv": "UV0, identity transform, zero shadow-view mip bias",
        "cutoff_bits": draw.cutoff_bits,
        "opaque_pipeline": format!("{:?}", opaque.id()),
        "all_discard_pipeline": format!("{:?}", discard.id()),
        "groups": groups,
        "range_keeps_page": GROUPS[0].page,
    });
    let buffer = readback.buffer.clone();
    let plane = readback.plane;
    encoder.map_buffer_on_submit(&readback.buffer, wgpu::MapMode::Read, .., move |result| {
        AsyncComputeTaskPool::get()
            .spawn(async move {
                let result = result
                    .map_err(|error| error.to_string())
                    .and_then(|()| save_planes(&buffer, plane, &output));
                match result {
                    Ok(metrics) => {
                        let accepted = metrics.qualified();
                        info!(?output, accepted, "c3_mask_stock_d32 compared");
                        write_report(
                            &output,
                            &serde_json::json!({
                                "accepted": accepted, "inputs": inputs, "d32": metrics,
                            }),
                        );
                    }
                    Err(error) => write_report(
                        &output,
                        &serde_json::json!({
                            "accepted": false, "refused": error, "inputs": inputs,
                        }),
                    ),
                }
            })
            .detach();
    });
    queue.submit([encoder.finish()]);
    Ok(())
}

#[derive(Default, Serialize)]
struct Metrics {
    stock_repeat: Delta,
    stock_written: u64,
    opaque_written: u64,
    stock_without_opaque: u64,
    alpha_holes: u64,
    all_discard_written: u64,
    range_erased: u64,
    range_other_changes: u64,
    files: Vec<RawPlane>,
}

impl Metrics {
    fn qualified(&self) -> bool {
        self.stock_repeat.different == 0
            && self.stock_written > 0
            && self.alpha_holes > 0
            && self.stock_without_opaque == 0
            && self.all_discard_written == 0
            && self.range_erased > 0
            && self.range_other_changes == 0
    }
}

#[derive(Serialize)]
struct RawPlane {
    arm: &'static str,
    path: PathBuf,
    blake3: String,
}

fn save_planes(buffer: &Buffer, plane: usize, output: &Path) -> Result<Metrics, String> {
    let result = (|| {
        let bytes = buffer
            .slice(..)
            .get_mapped_range()
            .map_err(|error| error.to_string())?;
        let mut metrics = Metrics::default();
        for (arm, name) in ARMS.into_iter().enumerate() {
            let raw = &bytes[arm * plane..(arm + 1) * plane];
            let path = output.with_extension(format!("{name}.d32"));
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .and_then(|mut file| file.write_all(raw))
                .map_err(|error| format!("{}: {error}", path.display()))?;
            metrics.files.push(RawPlane {
                arm: name,
                path,
                blake3: blake3::hash(raw).to_hex().to_string(),
            });
        }
        for offset in (0..plane).step_by(4) {
            let [stock, repeat, opaque, discard, range] = std::array::from_fn(|arm| {
                let start = arm * plane + offset;
                u32::from_le_bytes(bytes[start..start + 4].try_into().unwrap())
            });
            metrics.stock_repeat.record(stock, repeat);
            metrics.stock_written += u64::from(stock != 0);
            metrics.opaque_written += u64::from(opaque != 0);
            metrics.stock_without_opaque += u64::from(stock != 0 && opaque == 0);
            metrics.alpha_holes += u64::from(stock == 0 && opaque != 0);
            metrics.all_discard_written += u64::from(discard != 0);
            metrics.range_erased += u64::from(stock != 0 && range == 0);
            metrics.range_other_changes += u64::from(range != 0 && stock != range);
        }
        Ok(metrics)
    })();
    buffer.unmap();
    result
}
