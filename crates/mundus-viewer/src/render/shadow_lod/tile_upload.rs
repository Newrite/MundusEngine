//! Stage the fixed cooked caster buffers and complete alpha chains on the render queue.

use super::{
    tile_arena::{AlphaUpload, CasterArenaUpload},
    tile_payload::{ShadowPagePayloads, ShadowPageSource},
};
use bevy::render::{
    render_resource::{
        Buffer, BufferDescriptor, BufferUsages, Extent3d, Origin3d, TexelCopyBufferLayout,
        TexelCopyTextureInfo, Texture, TextureAspect, TextureDescriptor, TextureDimension,
        TextureFormat, TextureUsages,
    },
    renderer::{RenderDevice, RenderQueue},
};
use mundus_world::PlacementPageId;
use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

pub struct ArenaMesh {
    pub vertex: Buffer,
    pub index: Buffer,
    pub index_count: u32,
}

pub struct CasterArena {
    pub source: ShadowPageSource,
    pub payloads: ShadowPagePayloads,
    pub pages: BTreeMap<PlacementPageId, Range<u32>>,
    pub affines: Buffer,
    pub bounds: Buffer,
    pub meshes: BTreeMap<usize, ArenaMesh>,
    pub alpha: BTreeMap<usize, Texture>,
    pub body_bytes: u64,
}

pub struct ArenaUploader {
    arena: CasterArena,
    pending: VecDeque<Upload>,
    completed: Option<Arc<AtomicBool>>,
}

enum Upload {
    Buffer {
        buffer: Buffer,
        offset: u64,
        bytes: Box<[u8]>,
        cursor: usize,
    },
    Alpha {
        texture: Texture,
        image: AlphaUpload,
        mip: u32,
        byte: usize,
        in_mip: u32,
    },
}

impl ArenaUploader {
    pub fn new(device: &RenderDevice, plan: CasterArenaUpload) -> Option<Self> {
        let limits = device.limits();
        let poses = u64::from(plan.pose_count);
        if poses == 0
            || poses * 48 > u64::from(limits.max_storage_buffer_binding_size)
            || poses * 48 > limits.max_buffer_size
            || plan.meshes.values().any(|mesh| {
                mesh.vertex.len() as u64 > limits.max_buffer_size
                    || mesh.index.len() as u64 > limits.max_buffer_size
            })
            || plan.alpha.values().any(|alpha| {
                alpha.layout.width.max(alpha.layout.height) > limits.max_texture_dimension_2d
                    || alpha
                        .layout
                        .width
                        .checked_mul(alpha.layout.height)
                        .is_none()
                    || alpha.layout.width.checked_mul(4).is_none()
            })
        {
            return None;
        }
        let create = |label, size, usage| {
            device.create_buffer(&BufferDescriptor {
                label: Some(label),
                size,
                usage: usage | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let affines = create(
            "cooked sun caster affine arena",
            poses * 48,
            BufferUsages::STORAGE,
        );
        let bounds = create(
            "cooked sun caster bounds arena",
            poses * 32,
            BufferUsages::STORAGE,
        );
        let mut pages = BTreeMap::new();
        let mut meshes = BTreeMap::new();
        let mut alpha = BTreeMap::new();
        let mut pending = VecDeque::new();
        for (id, page) in plan.pages {
            pages.insert(id, page.first_pose..page.first_pose + page.pose_count);
            pending.push_back(Upload::buffer(
                &affines,
                u64::from(page.first_pose) * 48,
                page.affines,
            ));
            pending.push_back(Upload::buffer(
                &bounds,
                u64::from(page.first_pose) * 32,
                page.bounds,
            ));
        }
        for (slot, mesh) in plan.meshes {
            let vertex = create(
                "cooked static sun mesh vertices",
                mesh.vertex.len() as u64,
                BufferUsages::VERTEX,
            );
            let index = create(
                "cooked static sun mesh indices",
                mesh.index.len() as u64,
                BufferUsages::INDEX,
            );
            pending.push_back(Upload::buffer(&vertex, 0, mesh.vertex));
            pending.push_back(Upload::buffer(&index, 0, mesh.index));
            meshes.insert(
                slot,
                ArenaMesh {
                    vertex,
                    index,
                    index_count: mesh.index_count,
                },
            );
        }
        for (slot, image) in plan.alpha {
            let texture = device.create_texture(&TextureDescriptor {
                label: Some("fixed cooked sun alpha chain"),
                size: Extent3d {
                    width: image.layout.width,
                    height: image.layout.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: image.layout.mip_count,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: TextureFormat::Rgba8UnormSrgb,
                usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
                view_formats: &[],
            });
            pending.push_back(Upload::Alpha {
                texture: texture.clone(),
                image,
                mip: 0,
                byte: 0,
                in_mip: 0,
            });
            alpha.insert(slot, texture);
        }
        let arena = CasterArena {
            source: plan.source,
            payloads: plan.payloads,
            pages,
            affines,
            bounds,
            meshes,
            alpha,
            body_bytes: plan.body_bytes,
        };
        Some(Self {
            arena,
            pending,
            completed: None,
        })
    }

    /// bounded byte transfers and a monotonic CPU deadline. An unfinished
    /// writer keeps its exact aligned position for the following frame.
    pub fn issue(&mut self, queue: &RenderQueue, bytes: usize, deadline: Instant) -> usize {
        let mut remaining = bytes - bytes % 4;
        while remaining >= 4 && Instant::now() < deadline {
            let Some(next) = self.pending.front_mut() else {
                break;
            };
            let (copied, done) = next.write(queue, remaining);
            remaining -= copied;
            if done {
                self.pending.pop_front();
            }
        }
        bytes - bytes % 4 - remaining
    }

    pub fn after_submit(&mut self, queue: &RenderQueue) {
        if self.pending.is_empty() && self.completed.is_none() {
            let done = Arc::new(AtomicBool::new(false));
            self.completed = Some(done.clone());
            queue.on_submitted_work_done(move || {
                done.store(true, Ordering::Release);
            });
        }
    }

    pub fn is_ready(&self) -> bool {
        self.completed
            .as_ref()
            .is_some_and(|done| done.load(Ordering::Acquire))
    }

    pub fn publish(self) -> Option<CasterArena> {
        self.is_ready().then_some(self.arena)
    }
}

impl Upload {
    fn buffer(buffer: &Buffer, offset: u64, bytes: Box<[u8]>) -> Self {
        Self::Buffer {
            buffer: buffer.clone(),
            offset,
            bytes,
            cursor: 0,
        }
    }

    fn write(&mut self, queue: &RenderQueue, max: usize) -> (usize, bool) {
        match self {
            Self::Buffer {
                buffer,
                offset,
                bytes,
                cursor,
            } => {
                let count = max.min(bytes.len() - *cursor);
                if count != 0 {
                    queue.write_buffer(
                        buffer,
                        *offset + *cursor as u64,
                        &bytes[*cursor..*cursor + count],
                    );
                    *cursor += count;
                }
                (count, *cursor == bytes.len())
            }
            Self::Alpha {
                texture,
                image,
                mip,
                byte,
                in_mip,
            } => {
                let width = (image.layout.width >> *mip).max(1);
                let height = (image.layout.height >> *mip).max(1);
                let x = *in_mip % width;
                let y = *in_mip / width;
                let pixels = (max / 4).min(u32::MAX as usize) as u32;
                let rows = if x == 0 {
                    (pixels / width).min(height - y)
                } else {
                    0
                };
                let (write_width, write_height) = if rows != 0 {
                    (width, rows)
                } else {
                    (pixels.min(width - x), 1)
                };
                let copied = u64::from(write_width) * u64::from(write_height);
                let bytes = (copied * 4) as usize;
                queue.write_texture(
                    TexelCopyTextureInfo {
                        texture,
                        mip_level: *mip,
                        origin: Origin3d { x, y, z: 0 },
                        aspect: TextureAspect::All,
                    },
                    &image.data[*byte..*byte + bytes],
                    TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(write_width * 4),
                        rows_per_image: Some(write_height),
                    },
                    Extent3d {
                        width: write_width,
                        height: write_height,
                        depth_or_array_layers: 1,
                    },
                );
                *byte += bytes;
                *in_mip += copied as u32;
                if *in_mip == width * height {
                    *mip += 1;
                    *in_mip = 0;
                }
                (bytes, *mip == image.layout.mip_count)
            }
        }
    }
}
