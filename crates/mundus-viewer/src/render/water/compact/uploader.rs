//! Bounded opt-in donor preparation and queue ownership.

mod cook;

use super::{
    DonorSun, EffectiveAppearance, PlacementPageSource, ReadyGeometry, Request, cache::CachedDonor,
    publish_ready,
};
use bevy::{
    app::SubApp,
    diagnostic::FrameCount,
    pbr::{
        CompactPlanarDraw, CompactPlanarGeometry, CompactPlanarMaterial, PublishCompactPlanarDonor,
    },
    prelude::*,
    render::{
        Render, RenderStartup, RenderSystems,
        dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation},
        render_resource::*,
        renderer::{RenderDevice, RenderQueue},
        texture::GpuImage,
    },
    tasks::{AsyncComputeTaskPool, Task, block_on, poll_once},
};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, PartialEq)]
struct DonorSource {
    room: Entity,
    pages: PlacementPageSource,
    placement_revision: u64,
    terrain_revision: u64,
    appearance: EffectiveAppearance,
}

impl DonorSource {
    fn from_request(request: &Request) -> Option<Self> {
        Some(Self {
            room: request.receiver.room,
            pages: request.placement_pages.clone(),
            placement_revision: request.placement_revision,
            terrain_revision: request.terrain_revision,
            appearance: request.appearance.clone()?,
        })
    }
}

pub(super) fn install(render: &mut SubApp, cache: Arc<CachedDonor>, memory: DedicatedGpuBudget) {
    render
        .insert_resource(Runtime::new(cache, memory))
        .add_systems(RenderStartup, reset_device)
        .add_systems(
            Render,
            (
                prepare
                    .in_set(PublishCompactPlanarDonor)
                    .before(publish_ready),
                after_submit
                    .after(RenderSystems::Render)
                    .before(RenderSystems::Cleanup),
            ),
        );
}

#[derive(Resource)]
struct Runtime {
    cache: Arc<CachedDonor>,
    memory: DedicatedGpuBudget,
    source: Option<DonorSource>,
    cook: Option<Task<Result<cook::Cooked, String>>>,
    cooked: Option<cook::Cooked>,
    statics: Option<StaticDonor>,
    shade_task: Option<(DonorSun, Task<Result<Vec<u8>, String>>)>,
    shaded: Option<(DonorSun, Vec<u8>)>,
    shade: Option<ShadeDonor>,
    failed_source: bool,
    failed_sun: Option<DonorSun>,
    uploads: VecDeque<Upload>,
    fence: Option<Fence>,
    receipts: UploadReceipts,
}

struct Fence {
    finished: Arc<AtomicBool>,
    submitted: bool,
}

#[derive(Default)]
struct UploadReceipts {
    payload_bytes: u64,
    staging_charge: u64,
    writes: u64,
    batches: u64,
    max_staging_bytes: u64,
    max_write_cpu: Duration,
}

struct StaticDonor {
    vertices: Buffer,
    indices: Buffer,
    draws: Box<[cook::Draw]>,
    materials: Box<[GpuImage]>,
    instances: Arc<Box<[cook::Instance]>>,
    gpu_bytes: u64,
    cpu_retained_bytes: u64,
    allocation: DedicatedGpuReservation,
}

struct ShadeDonor {
    sun: DonorSun,
    geometry: Arc<CompactPlanarGeometry>,
    reported: bool,
    allocation: DedicatedGpuReservation,
}

impl Runtime {
    fn new(cache: Arc<CachedDonor>, memory: DedicatedGpuBudget) -> Self {
        Self {
            cache,
            memory,
            source: None,
            cook: None,
            cooked: None,
            statics: None,
            shade_task: None,
            shaded: None,
            shade: None,
            failed_source: false,
            failed_sun: None,
            uploads: VecDeque::new(),
            fence: None,
            receipts: UploadReceipts::default(),
        }
    }

    fn fence_current_submit(&mut self) {
        self.fence = Some(Fence {
            finished: Arc::new(AtomicBool::new(false)),
            submitted: false,
        });
    }

    fn uploads_complete(&mut self) -> bool {
        if self
            .fence
            .as_ref()
            .is_some_and(|fence| !fence.finished.load(Ordering::Acquire))
        {
            return false;
        }
        self.fence = None;
        true
    }

    fn clear_shade(&mut self) {
        self.shade = None;
        self.shaded = None;
    }

    fn clear_source(&mut self) {
        self.uploads.clear();
        self.clear_shade();
        self.statics = None;
        self.source = None;
        self.cooked = None;
        self.receipts = UploadReceipts::default();
    }

    fn reclaim_pressure(&mut self) -> bool {
        if self.memory.pressure() == 0 {
            return false;
        }
        if let Some(shade) = self.shade.take() {
            self.uploads.clear();
            trace!(
                bytes = shade.allocation.bytes(),
                "retire compact donor shade under pressure"
            );
            drop(shade);
        }
        if self.memory.pressure() != 0
            && let Some(statics) = self.statics.take()
        {
            trace!(
                bytes = statics.allocation.bytes(),
                "retire compact donor static storage under pressure"
            );
            drop(statics);
            self.clear_source();
        }
        true
    }

    fn switch_source(&mut self, source: DonorSource) {
        // Wait on any non-preemptible worker before granting another budget.
        if let Some(task) = self.cook.as_mut()
            && block_on(poll_once(task)).is_none()
        {
            return;
        }
        self.cook = None;
        if let Some((_, task)) = self.shade_task.as_mut()
            && block_on(poll_once(task)).is_none()
        {
            return;
        }
        self.shade_task = None;
        self.clear_source();
        self.source = Some(source.clone());
        self.failed_source = false;
        self.failed_sun = None;
        let cache = self.cache.clone();
        self.cook =
            Some(AsyncComputeTaskPool::get().spawn(async move { cook::reopen(source, &cache) }));
    }

    fn advance(
        &mut self,
        request: &Request,
        device: &RenderDevice,
        queue: &RenderQueue,
        sampler: &DefaultImageSampler,
    ) -> Option<Arc<CompactPlanarGeometry>> {
        let source = DonorSource::from_request(request)?;
        if !self.cache.current_owner(
            &source.pages.0,
            source.placement_revision,
            source.terrain_revision,
        ) {
            // A changed source in the same room invalidates this backing.
            // Other rooms can still return to the same immutable cache.
            if self.source.as_ref().is_some_and(|previous| {
                previous.room == source.room || previous.pages == source.pages
            }) {
                self.clear_source();
            }
            return None;
        }
        if self.source.as_ref() != Some(&source) {
            self.switch_source(source);
            return None;
        }
        if self.failed_source {
            return None;
        }
        if let Some(task) = self.cook.as_mut() {
            let cooked = block_on(poll_once(task))?;
            self.cook = None;
            match cooked {
                Ok(cooked) => self.cooked = Some(cooked),
                Err(reason) => {
                    warn!(%reason, "compact donor source stayed unavailable");
                    self.failed_source = true;
                    return None;
                }
            }
        }
        if let Some(cooked) = &self.cooked {
            let allocation = self.memory.reserve(cooked.static_gpu_bytes)?;
            let cooked = self.cooked.take().expect("ready compact donor");
            if let Err(reason) = self.allocate_static(device, sampler, cooked, allocation) {
                warn!(%reason, "compact donor source stayed unavailable");
                self.failed_source = true;
            }
            return None;
        }
        let sun = request.sun;
        if self.shade.as_ref().is_some_and(|shade| shade.sun != sun) {
            self.uploads.clear();
            self.clear_shade();
            return None;
        }
        if !self.uploads.is_empty() {
            self.upload_batch(queue);
            return None;
        }

        let statics = self.statics.as_ref()?;
        if let Some(shade) = &mut self.shade {
            if !shade.reported {
                use mundus_world::hlod::HlodGroupCell::{Cell, Parent};
                let (Cell(cell) | Parent(cell)) = self.cache.policy.group;
                info!(room = ?request.receiver.room, ?cell, sun_revision = sun.revision,
                    gpu_bytes = statics.gpu_bytes, cpu_retained_bytes = statics.cpu_retained_bytes,
                    cumulative_uploaded_bytes = self.receipts.payload_bytes,
                    cumulative_staging_charge = self.receipts.staging_charge,
                    writes = self.receipts.writes, batches = self.receipts.batches,
                    max_in_flight_staging_bytes = self.receipts.max_staging_bytes,
                    max_write_cpu_us = self.receipts.max_write_cpu.as_micros(),
                    "compact donor complete on current render queue");
                shade.reported = true;
            }
            return Some(shade.geometry.clone());
        }
        if self.failed_sun == Some(sun) {
            return None;
        }
        if let Some((prepared_sun, task)) = self.shade_task.as_mut() {
            let prepared_sun = *prepared_sun;
            let result = block_on(poll_once(task))?;
            self.shade_task = None;
            if prepared_sun == sun {
                match result {
                    Ok(bytes) => self.shaded = Some((sun, bytes)),
                    Err(reason) => {
                        warn!(%reason, "compact donor shade stayed unavailable");
                        self.failed_sun = Some(sun);
                        return None;
                    }
                }
            }
        }
        if self.shaded.as_ref().is_some_and(|(known, _)| *known != sun) {
            self.shaded = None;
        }
        if let Some((_, bytes)) = &self.shaded {
            let mut allocation = self.memory.reserve(bytes.len() as u64)?;
            let (_, bytes) = self.shaded.take().expect("ready compact donor shade");
            allocation.begin_allocation();
            let instances = buffer(
                device,
                "compact planar instances",
                bytes.len(),
                BufferUsages::VERTEX,
            );
            let retired = instances.clone();
            allocation.destroy_after_use(move || retired.destroy());
            allocation.confirm();
            let geometry = Arc::new(CompactPlanarGeometry {
                vertices: statics.vertices.clone(),
                indices: statics.indices.clone(),
                instances: instances.clone(),
                draws: statics
                    .draws
                    .iter()
                    .map(|draw| CompactPlanarDraw {
                        indices: draw.indices.clone(),
                        base_vertex: draw.base_vertex,
                        instances: draw.instances.clone(),
                        material: draw
                            .texture
                            .map_or(CompactPlanarMaterial::Untextured, |slot| {
                                CompactPlanarMaterial::Textured {
                                    image: statics.materials[slot].clone(),
                                    alpha_cutoff: draw.alpha,
                                }
                            }),
                    })
                    .collect(),
            });
            trace!(bytes = allocation.bytes(), "admit compact donor shade");
            self.uploads.push_back(Upload::buffer(instances, bytes));
            self.shade = Some(ShadeDonor {
                sun,
                geometry,
                reported: false,
                allocation,
            });
            return None;
        }
        let instances = statics.instances.clone();
        self.shade_task = Some((
            sun,
            AsyncComputeTaskPool::get().spawn(async move { cook::shade(&instances, sun) }),
        ));
        None
    }

    fn upload_batch(&mut self, queue: &RenderQueue) {
        let start = Instant::now();
        let cap = self.cache.policy.upload_bytes_per_frame.get();
        let mut remaining = cap;
        while let Some(upload) = self.uploads.front_mut() {
            let Some(write) = upload.write(queue, remaining) else {
                break;
            };
            self.receipts.writes += 1;
            self.receipts.payload_bytes += write.payload;
            remaining -= write.charge;
            if write.done {
                self.uploads.pop_front();
            }
        }
        let charged = u64::from(cap - remaining);
        debug_assert!(
            charged > 0,
            "a new batch must fit at least one upload chunk"
        );
        self.receipts.batches += 1;
        self.receipts.staging_charge += charged;
        self.receipts.max_staging_bytes = self.receipts.max_staging_bytes.max(charged);
        self.receipts.max_write_cpu = self.receipts.max_write_cpu.max(start.elapsed());
        self.fence_current_submit();
    }

    fn allocate_static(
        &mut self,
        device: &RenderDevice,
        sampler: &DefaultImageSampler,
        cooked: cook::Cooked,
        mut allocation: DedicatedGpuReservation,
    ) -> Result<(), String> {
        let started = Instant::now();
        let limits = device.limits();
        let upload_bytes = self.cache.policy.upload_bytes_per_frame.get();
        if upload_bytes < 4
            || [
                cooked.vertices.len() as u64,
                cooked.indices.len() as u64,
                cooked.instances.len() as u64 * cook::INSTANCE_BYTES as u64,
            ]
            .iter()
            .any(|&size| size == 0 || size > limits.max_buffer_size)
            || cooked.textures.iter().any(|texture| {
                texture.width.max(texture.height) > limits.max_texture_dimension_2d
                    || (u64::from(texture.width) * 4)
                        .next_multiple_of(u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT))
                        > u64::from(upload_bytes)
            })
        {
            return Err("compact donor target or row exceeds render device/upload limits".into());
        }
        allocation.begin_allocation();
        let vertices = buffer(
            device,
            "compact planar vertices",
            cooked.vertices.len(),
            BufferUsages::VERTEX,
        );
        let indices = buffer(
            device,
            "compact planar indices",
            cooked.indices.len(),
            BufferUsages::INDEX,
        );
        let mut writes = VecDeque::from([
            Upload::buffer(vertices.clone(), cooked.vertices),
            Upload::buffer(indices.clone(), cooked.indices),
        ]);
        let mut materials = Vec::with_capacity(cooked.textures.len());
        for source in cooked.textures {
            let descriptor = TextureDescriptor {
                label: Some("compact planar cooked RGBA"),
                format: TextureFormat::Rgba8UnormSrgb,
                size: Extent3d {
                    width: source.width,
                    height: source.height,
                    depth_or_array_layers: 1,
                },
                dimension: TextureDimension::D2,
                mip_level_count: source.mip_count,
                sample_count: 1,
                usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
                view_formats: &[],
            };
            let texture = device.create_texture(&descriptor);
            materials.push(GpuImage {
                texture: texture.clone(),
                texture_view: texture.create_view(&Default::default()),
                sampler: (**sampler).clone(),
                texture_descriptor: descriptor,
                texture_view_descriptor: None,
                had_data: true,
            });
            writes.push_back(Upload::Texture {
                texture,
                source,
                mip: 0,
                row: 0,
                offset: 0,
            });
        }
        // Bound geometry and materials in the eye can still hold handles
        // after the uploader withdraws this source. Destroy the descriptors
        // after the last submitted reader even if those handles still exist.
        let buffers = [vertices.clone(), indices.clone()];
        let textures: Vec<_> = materials
            .iter()
            .map(|image| image.texture.clone())
            .collect();
        allocation.destroy_after_use(move || {
            for buffer in buffers {
                buffer.destroy();
            }
            for texture in textures {
                texture.destroy();
            }
        });
        allocation.confirm();
        trace!(
            bytes = allocation.bytes(),
            vertex_buffer = ?vertices.id(),
            index_buffer = ?indices.id(),
            albedo_textures = materials.len(),
            "admit compact donor static storage"
        );
        self.statics = Some(StaticDonor {
            vertices,
            indices,
            draws: cooked.draws,
            materials: materials.into_boxed_slice(),
            instances: Arc::new(cooked.instances),
            gpu_bytes: cooked.gpu_bytes,
            cpu_retained_bytes: cooked.cpu_retained_bytes,
            allocation,
        });
        self.uploads = writes;
        info!(
            logical_gpu_bytes = cooked.gpu_bytes,
            static_transfers = self.uploads.len(),
            allocation_elapsed_us = started.elapsed().as_micros(),
            "compact donor GPU storage reserved"
        );
        Ok(())
    }
}

fn reset_device(mut runtime: ResMut<Runtime>) {
    runtime.clear_source();
    runtime.fence = None;
}

fn prepare(
    mut commands: Commands,
    frame: Res<FrameCount>,
    requests: Query<(Entity, &Request)>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    sampler: Res<DefaultImageSampler>,
    mut runtime: ResMut<Runtime>,
) {
    if runtime.reclaim_pressure() || !runtime.uploads_complete() {
        return;
    }
    let Ok((eye, request)) = requests.single() else {
        return;
    };
    if let Some(geometry) = runtime.advance(request, &device, &queue, &sampler) {
        commands.entity(eye).insert(ReadyGeometry {
            frame: frame.0,
            request: request.clone(),
            geometry,
        });
    }
}

fn after_submit(mut runtime: ResMut<Runtime>, queue: Res<RenderQueue>) {
    if let Some(fence) = &mut runtime.fence
        && !fence.submitted
    {
        fence.submitted = true;
        let finished = fence.finished.clone();
        queue.on_submitted_work_done(move || finished.store(true, Ordering::Release));
    }
    runtime.memory.fence_retired(&queue);
}

fn buffer(device: &RenderDevice, label: &'static str, len: usize, usages: BufferUsages) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some(label),
        size: len as u64,
        usage: usages | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

enum Upload {
    Buffer {
        buffer: Buffer,
        bytes: Vec<u8>,
        offset: usize,
    },
    Texture {
        texture: Texture,
        source: cook::Texture,
        mip: u32,
        row: u32,
        offset: usize,
    },
}

struct UploadWrite {
    payload: u64,
    charge: u32,
    done: bool,
}

impl Upload {
    fn buffer(buffer: Buffer, bytes: Vec<u8>) -> Self {
        Self::Buffer {
            buffer,
            bytes,
            offset: 0,
        }
    }

    /// Issue one affordable buffer piece or mip row span within the remainder.
    /// Texture rows are charged at padded copy alignment.
    fn write(&mut self, queue: &RenderQueue, grant: u32) -> Option<UploadWrite> {
        match self {
            Self::Buffer {
                buffer,
                bytes,
                offset,
            } => {
                let count = (bytes.len() - *offset).min((grant as usize) & !3);
                if count == 0 {
                    return None;
                }
                queue.write_buffer(buffer, *offset as u64, &bytes[*offset..*offset + count]);
                *offset += count;
                Some(UploadWrite {
                    payload: count as u64,
                    charge: count as u32,
                    done: *offset == bytes.len(),
                })
            }
            Self::Texture {
                texture,
                source,
                mip,
                row,
                offset,
            } => {
                let width = (source.width >> *mip).max(1);
                let height = (source.height >> *mip).max(1);
                let stride = width * 4;
                let padded = stride.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
                let rows = (height - *row).min(grant / padded);
                if rows == 0 {
                    return None;
                }
                let count = stride as usize * rows as usize;
                queue.write_texture(
                    TexelCopyTextureInfo {
                        texture,
                        mip_level: *mip,
                        origin: Origin3d {
                            x: 0,
                            y: *row,
                            z: 0,
                        },
                        aspect: TextureAspect::All,
                    },
                    &source.rgba[*offset..*offset + count],
                    TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(stride),
                        rows_per_image: Some(rows),
                    },
                    Extent3d {
                        width,
                        height: rows,
                        depth_or_array_layers: 1,
                    },
                );
                *offset += count;
                *row += rows;
                if *row == height {
                    *mip += 1;
                    *row = 0;
                }
                Some(UploadWrite {
                    payload: count as u64,
                    charge: padded * rows,
                    done: *mip == source.mip_count,
                })
            }
        }
    }
}
