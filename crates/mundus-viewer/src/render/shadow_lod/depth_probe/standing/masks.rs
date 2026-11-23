//! A one-shot prepared-state receipt at the existing native C3 hold.
use crate::{
    geometry::MeshStream,
    texture::{ResidentShadowTail, TextureStream},
};
use bevy::{
    pbr::{PreparedMaskedShadowDraw, Shadow, ShadowOverlayView, StaticMeshShadowLods},
    prelude::*,
    render::{
        Render, RenderSystems,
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
    sync::Arc,
};

#[derive(Resource)]
pub(super) struct Capture {
    path: PathBuf,
    pending: Option<Pending>,
}

struct Pending {
    row: u64,
    mesh_frame: u64,
    owner: (Entity, Entity),
    tails: HashMap<AssetId<Image>, (String, ResidentShadowTail)>,
    meshes: HashMap<AssetId<Mesh>, MeshSource>,
    paired: Option<(AssetId<Mesh>, Arc<[u32]>)>,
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
    pub(super) fn extract(
        &mut self,
        row: u64,
        mesh_frame: u64,
        owner: (Entity, Entity),
        textures: &TextureStream,
        meshes: &MeshStream,
        paired: Option<(AssetId<Mesh>, Arc<[u32]>)>,
    ) {
        self.pending = Some(Pending {
            row,
            mesh_frame,
            owner,
            tails: textures
                .shadow_tails()
                .map(|(asset, tail)| (tail.image, (asset.to_owned(), tail)))
                .collect(),
            meshes: meshes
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
                .collect(),
            paired,
        });
    }
}

pub(super) fn install(app: &mut SubApp, path: PathBuf) {
    app.insert_resource(Capture {
        path,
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

fn capture(world: &mut World) {
    let Some((path, pending)) = world.resource_scope(|_, mut capture: Mut<Capture>| {
        Some((capture.path.clone(), capture.pending.take()?))
    }) else {
        return;
    };
    let Some((view, total, receipts)) = inspect(world, &pending) else {
        warn!("c3_mask_receipts unavailable flight_row={}", pending.row);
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
            let paired_digest = paired.map(|(_, indices)| {
                let mut digest = blake3::Hasher::new();
                for index in indices.iter() {
                    digest.update(&index.to_le_bytes());
                }
                digest.finalize()
            });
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

struct Receipt {
    asset: String,
    tail: ResidentShadowTail,
    sampler: wgpu::SamplerDescriptor<'static>,
    draw: PreparedMaskedShadowDraw,
    mesh: MeshSource,
    paired: bool,
}

fn inspect(world: &World, pending: &Pending) -> Option<(ShadowOverlayView, u32, Vec<Receipt>)> {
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
    phase
        .visit_prepared::<Infallible>(world, |item, kind| {
            let receipt = (|| {
                let draw = PreparedMaskedShadowDraw::resolved(world, &view, &item, kind)?;
                let mesh = pending.meshes.get(&draw.effective_mesh)?;
                let paired = draw.selected_pipeline != draw.stock_pipeline;
                let expected_indices = if paired {
                    let (id, indices) = pending.paired.as_ref()?;
                    if *id != draw.effective_mesh || draw.indices.start != 0 {
                        return None;
                    }
                    indices.len()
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
                variants
                    .insert((
                        draw.effective_mesh,
                        draw.selected_pipeline,
                        draw.material,
                        tail.slot,
                    ))
                    .then(|| Receipt {
                        asset: asset.clone(),
                        tail: tail.clone(),
                        sampler,
                        draw,
                        mesh: mesh.clone(),
                        paired,
                    })
            })();
            receipts.extend(receipt);
            Ok(true)
        })
        .ok()?;
    Some((view, total, receipts))
}
