//! A one-shot prepared-state receipt at the existing native C3 hold.
mod d32;

use crate::{
    Pilot,
    geometry::MeshStream,
    stream::Stream,
    texture::{ResidentShadowTail, TextureStream},
};
use bevy::{
    pbr::{
        PreparedMaskedShadowDraw, Shadow, ShadowOverlayView, StaticMeshInstances,
        StaticMeshShadowLods,
    },
    prelude::*,
    render::{
        MainWorld, Render, RenderSystems,
        render_asset::RenderAssets,
        render_phase::ViewBinnedRenderPhases,
        render_resource::{DefaultImageSampler, DefaultImageSamplerDescriptor},
        texture::GpuImage,
    },
    tasks::AsyncComputeTaskPool,
};
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    fs::OpenOptions,
    io::{BufWriter, Write},
    ops::Range,
    path::PathBuf,
};

#[derive(Resource)]
pub(super) struct Capture {
    receipt: Option<PathBuf>,
    depth: Option<PathBuf>,
    stock_only: bool,
    pending: Option<Pending>,
}

struct Pending {
    row: u64,
    mesh_frame: u64,
    owner: (Entity, Entity),
    tails: HashMap<AssetId<Image>, (String, ResidentShadowTail)>,
    meshes: HashMap<AssetId<Mesh>, MeshSource>,
    paired: Option<(AssetId<Mesh>, u32, blake3::Hash)>,
    cooked: Option<d32::CookedGroups>,
    stock_only: bool,
    camera: Option<Transform>,
}

#[derive(Clone)]
struct MeshSource {
    asset: String,
    key: String,
    slot: usize,
    level: usize,
    bytes: Range<u64>,
    vertices: u32,
    indices: u32,
}

impl Capture {
    pub(super) fn extract<'a>(
        &mut self,
        row: u64,
        mesh_frame: u64,
        owner: (Entity, Entity),
        main: &MainWorld,
        paired: Option<(AssetId<Mesh>, u32, blake3::Hash)>,
        groups: impl Iterator<Item = (Entity, &'a StaticMeshInstances, AssetId<Mesh>)>,
    ) {
        let meshes = main
            .resource::<MeshStream>()
            .shadow_capture_tiers()
            .filter_map(|(id, slot, level, asset)| {
                let lod = asset.lods.get(level)?;
                Some((
                    id,
                    MeshSource {
                        asset: asset.id.clone(),
                        key: asset.key.clone(),
                        slot,
                        level,
                        bytes: asset.range(level)?,
                        vertices: lod.vertices,
                        indices: lod.indices,
                    },
                ))
            })
            .collect::<HashMap<_, _>>();
        let cooked = self.depth.as_ref().and_then(|_| {
            d32::CookedGroups::extract(
                main,
                owner.0,
                groups.filter_map(|(entity, group, mesh)| {
                    d32::Family::from_mesh(&meshes.get(&mesh)?.asset)?;
                    Some((entity, group))
                }),
            )
        });
        self.pending = Some(Pending {
            row,
            mesh_frame,
            owner,
            tails: main
                .resource::<TextureStream>()
                .shadow_tails()
                .map(|(asset, tail)| (tail.image, (asset.to_owned(), tail)))
                .collect(),
            meshes,
            paired,
            cooked,
            stock_only: self.stock_only,
            camera: main
                .get::<GlobalTransform>(owner.0)
                .map(GlobalTransform::compute_transform),
        });
    }
}

pub(super) fn install(app: &mut SubApp, receipt: Option<PathBuf>, depth: Option<PathBuf>) {
    let stock_only = depth.is_some()
        && std::env::var_os("MUNDUS_C3_MASK_D32_STOCK_ONLY").as_deref() == Some("1".as_ref());
    if depth.is_some() {
        app.insert_resource(d32::ControlPipelines::new(stock_only))
            .add_systems(
                Render,
                d32::prepare_opaque_pipelines
                    .after(super::super::super::PrepareShadowLods)
                    .after(super::super::super::prepare_paired)
                    .before(capture),
            );
    }
    app.insert_resource(Capture {
        receipt,
        depth,
        stock_only,
        pending: None,
    })
    .add_systems(
        Render,
        capture
            .after(super::super::super::PrepareShadowLods)
            .after(super::super::super::prepare_paired)
            .before(RenderSystems::Render),
    );
}

pub(super) fn five_degrees(
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    mut suns: Query<&mut Transform, With<DirectionalLight>>,
) {
    let Some(entity) = stream.exterior_sun(&pilot.space) else {
        return;
    };
    let Ok(mut sun) = suns.get_mut(entity) else {
        return;
    };
    let rays = sun.rotation * Vec3::NEG_Z;
    let angle = 5_f32.to_radians();
    let Some(horizontal) = Vec3::new(rays.x, 0., rays.z).try_normalize() else {
        return;
    };
    if (rays.y + angle.sin()).abs() > 1e-6 {
        sun.look_to(horizontal * angle.cos() - Vec3::Y * angle.sin(), Vec3::Y);
    }
}

fn capture(world: &mut World) {
    let Some((path, depth, pending)) = world.resource_scope(|_, mut capture: Mut<Capture>| {
        Some((
            capture.receipt.clone(),
            capture.depth.clone(),
            capture.pending.take()?,
        ))
    }) else {
        return;
    };
    let candidates = inspect(world, &pending);
    if let Some(path) = depth {
        d32::run(world, path, &pending, candidates.as_ref());
    }
    let Some(Inspected {
        view,
        total,
        receipts,
        ..
    }) = candidates
    else {
        warn!("c3_mask_receipts unavailable flight_row={}", pending.row);
        return;
    };
    let Some(path) = path else {
        return;
    };
    let Pending {
        row,
        mesh_frame,
        paired,
        ..
    } = pending;
    AsyncComputeTaskPool::get().spawn(async move {
        let written = || -> std::io::Result<()> {
            let mut out = BufWriter::new(OpenOptions::new().write(true).create_new(true).open(&path)?);
            writeln!(out, "flight_row={row} mesh_frame={mesh_frame} producer={view:?} bound_draws={total} variants={}", receipts.len())?;
            let paired_digest = paired.map(|(_, _, digest)| digest);
            for receipt in receipts {
                let tail = &receipt.tail;
                let mesh = &receipt.mesh;
                writeln!(
                    out,
                    "texture_asset={} texture_slot={} texture={:?} base_mip={} tail={:?} tail_digest={} sampler={:?} mesh_asset={} mesh_slot={} lod={} key={} bytes={:?} paired_index_digest={:?} draw={:?}",
                    receipt.asset, tail.slot, tail.texture, tail.base_mip, tail.tail, tail.digest.to_hex(),
                    receipt.sampler, mesh.asset, mesh.slot, mesh.level, mesh.key, mesh.bytes,
                    receipt.paired.then_some(paired_digest).flatten(), receipt.draw,
                )?;
            }
            out.flush()
        };
        match written() {
            Ok(()) => info!("c3_mask_receipts_saved flight_row={row} bound_draws={total}"),
            Err(error) => error!("c3_mask_receipts_failed flight_row={row} {error}"),
        }
    }).detach();
}

#[derive(Clone)]
struct Receipt {
    asset: String,
    tail: ResidentShadowTail,
    sampler: wgpu::SamplerDescriptor<'static>,
    draw: PreparedMaskedShadowDraw,
    mesh: MeshSource,
    paired: bool,
}

struct Inspected {
    view: ShadowOverlayView,
    total: u32,
    receipts: Vec<Receipt>,
    cases: [d32::Cohort; 2],
}

fn inspect(world: &World, pending: &Pending) -> Option<Inspected> {
    let entity = world
        .get_resource::<StaticMeshShadowLods>()?
        .prepared_view()?;
    let view = ShadowOverlayView::current(world, entity)?;
    if !super::super::super::owned_fourth_cascade(view.retained, pending.owner.0, pending.owner.1) {
        return None;
    }
    let phases = world.get_resource::<ViewBinnedRenderPhases<Shadow>>()?;
    let phase = phases.get(&view.retained)?;
    let images = world.get_resource::<RenderAssets<GpuImage>>()?;
    let default_sampler = world.get_resource::<DefaultImageSampler>()?;
    let descriptor = world.get_resource::<DefaultImageSamplerDescriptor>()?;
    let mut total = 0;
    let mut variants = HashSet::new();
    let mut receipts = Vec::new();
    let mut cases = [d32::Cohort::default(), d32::Cohort::default()];
    phase
        .visit_prepared::<Infallible>(world, |item, kind| {
            let receipt = (|| {
                let draw = PreparedMaskedShadowDraw::resolved(world, &view, &item, kind)?;
                let mesh = pending.meshes.get(&draw.effective_mesh)?;
                let paired = draw.selected_pipeline != draw.stock_pipeline;
                let expected_indices = if paired {
                    let (id, count, _) = pending.paired?;
                    if id != draw.effective_mesh || draw.indices.start != 0 {
                        return None;
                    }
                    count as usize
                } else {
                    mesh.indices as usize
                };
                if draw.indices.len() != expected_indices || draw.vertex_count != mesh.vertices {
                    return None;
                }
                let (asset, tail) = pending.tails.get(&draw.image)?;
                let image = images.get(draw.image)?;
                let sampler = tail.bound_sampler(
                    image,
                    (draw.texture_view, draw.sampler),
                    default_sampler,
                    descriptor,
                )?;
                total += 1;
                Some(Receipt {
                    asset: asset.clone(),
                    tail: tail.clone(),
                    sampler,
                    draw,
                    mesh: mesh.clone(),
                    paired,
                })
            })();
            if let Some(receipt) = receipt {
                let draw = &receipt.draw;
                if variants.insert((
                    draw.effective_mesh,
                    draw.selected_pipeline,
                    draw.material,
                    receipt.tail.slot,
                )) {
                    receipts.push(receipt.clone());
                }
                if let Some(family) = d32::Family::from_mesh(&receipt.mesh.asset)
                    && let Some(inputs) = &pending.cooked
                {
                    cases[family as usize].consider(
                        inputs,
                        family,
                        item,
                        receipt,
                        total,
                        pending.stock_only,
                    );
                }
            }
            Ok(true)
        })
        .ok()?;
    Some(Inspected {
        view,
        total,
        receipts,
        cases,
    })
}
