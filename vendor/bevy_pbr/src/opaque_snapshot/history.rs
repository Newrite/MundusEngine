use super::*;
use bevy_math::{Mat4, Quat, UVec4};
use bevy_render::{render_asset::RenderAssets, texture::GpuImage};
use std::sync::atomic::{AtomicU8, Ordering};

/// Work encoded by the current eye's opaque export. A temporal draw can still
/// reject individual history samples for disocclusion or a changed surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SsrHistoryPass {
    Unallocated,
    AwaitingDraw,
    Seeded,
    Reprojected,
}

/// Optional incremental budget for one eye's SSR radiance history. The
/// ordinary current-frame snapshot remains available when the budget is full.
#[derive(Component, Clone, Copy, PartialEq, Eq, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct SsrHistoryBudget {
    pub max_bytes: u64,
    pub max_gpu_us: u32,
    pub estimated_ns_per_pixel: u32,
}

impl SsrHistoryBudget {
    fn admits(self, size: Extent3d) -> bool {
        let pixels = u64::from(size.width) * u64::from(size.height);
        self.estimated_ns_per_pixel > 0
            && snapshot_bytes(size)
                .saturating_add(ViewUniform::min_size().get())
                <= self.max_bytes
            && pixels
                .saturating_mul(u64::from(self.estimated_ns_per_pixel))
                .div_ceil(1000)
                <= u64::from(self.max_gpu_us)
    }
}

#[derive(Clone, Copy)]
struct Stamp {
    frame: u32,
    target: WaterEyeTarget,
    image: Option<TextureId>,
    viewport: UVec4,
    lens: Mat4,
    position: Vec3,
    rotation: Quat,
}

impl Stamp {
    fn follows(self, old: Self) -> bool {
        self.frame == old.frame.wrapping_add(1)
            && self.target == old.target
            && self.image == old.image
            && self.viewport == old.viewport
            && self.lens.abs_diff_eq(old.lens, 1e-5)
            && self.position.distance_squared(old.position) < 4.
            && self.rotation.dot(old.rotation).abs() > std::f32::consts::FRAC_1_SQRT_2
    }
}

pub(super) struct History {
    other: Texture,
    pub(super) view: TextureView,
    pub(super) uniform: Buffer,
    stamp: Stamp,
    pub(super) usable: bool,
    encoded: AtomicU8,
    allocation: Option<DedicatedGpuReservation>,
}

impl Drop for History {
    fn drop(&mut self) {
        if let Some(allocation) = &mut self.allocation {
            let texture = self.other.clone();
            let uniform = self.uniform.clone();
            allocation.destroy_after_use(move || {
                trace!(texture = ?texture.id(), "release reflection history at queue completion");
                texture.destroy();
                uniform.destroy();
            });
        }
    }
}

impl History {
    #[cfg(feature = "render-debug")]
    pub(super) fn candidate_frame(&self) -> u32 {
        // "usable" requires the texture and uniform from the immediate predecessor.
        self.stamp.frame.wrapping_sub(1)
    }

    pub(super) fn record_draw(&self, temporal: bool) {
        self.encoded
            .store(if temporal { 2 } else { 1 }, Ordering::Relaxed);
    }

    pub(super) fn pass(&self) -> SsrHistoryPass {
        match self.encoded.load(Ordering::Relaxed) {
            2 => SsrHistoryPass::Reprojected,
            1 => SsrHistoryPass::Seeded,
            _ => SsrHistoryPass::AwaitingDraw,
        }
    }
}

pub(super) fn prepare(
    mut views: Query<
        (
            &ExtractedCamera,
            &ExtractedView,
            &mut SnapshotTexture,
            Option<&SsrHistoryBudget>,
        ),
        With<OpaqueSnapshot>,
    >,
    device: Res<RenderDevice>,
    memory: Option<Res<ReflectionMemory>>,
    images: Res<RenderAssets<GpuImage>>,
    frame: Res<FrameCount>,
    cache: Res<PipelineCache>,
    pipeline: Res<SnapshotPipeline>,
) {
    for (camera, view, mut snapshot, budget) in &mut views {
        let size = snapshot.texture.size();
        let target = eye_target(camera);
        let image = match target {
            Some(WaterEyeTarget::Image(id)) => images.get(id).map(|i| i.texture.id()),
            _ => None,
        };
        let Some(target) = target.filter(|t| {
            budget.is_some_and(|b| b.admits(size))
                && camera.sorted_camera_index_for_target == 0
                && (!matches!(t, WaterEyeTarget::Image(_)) || image.is_some())
        }) else {
            if snapshot.history.is_some() {
                snapshot.history = None;
            }
            continue;
        };
        let pose = view.world_from_view.compute_transform();
        let stamp = Stamp {
            frame: frame.0,
            target,
            image,
            viewport: view.viewport,
            lens: view.clip_from_view,
            position: pose.translation,
            rotation: pose.rotation,
        };
        let SnapshotTexture {
            texture,
            view,
            history,
            ..
        } = &mut *snapshot;
        if let Some(old) = history {
            old.usable = old.encoded.swap(0, Ordering::Relaxed) != 0 && stamp.follows(old.stamp);
            old.stamp = stamp;
            std::mem::swap(texture, &mut old.other);
            std::mem::swap(view, &mut old.view);
        } else {
            let bytes = snapshot_bytes(size) + ViewUniform::min_size().get();
            let Some(mut allocation) = ReflectionMemory::reserve(memory.as_deref(), bytes) else {
                continue;
            };
            pipeline
                .temporal
                .get_or_init(|| cache.queue_render_pipeline(pipeline.temporal_descriptor.clone()));
            if let Some(allocation) = &mut allocation {
                allocation.begin_allocation();
            }
            let other = snapshot_texture(&device, size, "mundus.lighting/reflection/ssr_radiance");
            let uniform = device.create_buffer(&BufferDescriptor {
                label: Some("mundus.lighting/reflection/ssr_history_uniform"),
                size: ViewUniform::min_size().get(),
                usage: BufferUsages::COPY_DST | BufferUsages::UNIFORM,
                mapped_at_creation: false,
            });
            if let Some(allocation) = &mut allocation {
                allocation.confirm();
                trace!(texture = ?other.id(), bytes = allocation.bytes(), "admit reflection history");
            }
            *history = Some(History {
                view: other.create_view(&TextureViewDescriptor::default()),
                other,
                uniform,
                stamp,
                usable: false,
                encoded: AtomicU8::new(0),
                allocation,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn admission_uses_the_actual_half_resolution_allocation_and_work() {
        let size = Extent3d {
            width: 800,
            height: 450,
            depth_or_array_layers: 1,
        };
        let yes = SsrHistoryBudget {
            max_bytes: 800 * 450 * 8 + ViewUniform::min_size().get(),
            max_gpu_us: 1440,
            estimated_ns_per_pixel: 4,
        };
        assert!(yes.admits(size));
        assert!(
            !SsrHistoryBudget {
                max_gpu_us: 1439,
                ..yes
            }
            .admits(size)
        );
        assert!(
            !SsrHistoryBudget {
                max_bytes: yes.max_bytes - 1,
                ..yes
            }
            .admits(size)
        );
        assert!(!yes.admits(Extent3d { width: 801, ..size }));
    }
    #[test]
    fn camera_cut_resize_missing_frame_and_target_replacement_reset() {
        let base = Stamp {
            frame: 10,
            target: WaterEyeTarget::Window(Entity::PLACEHOLDER),
            image: None,
            viewport: UVec4::new(0, 0, 800, 600),
            lens: Mat4::IDENTITY,
            position: Vec3::ZERO,
            rotation: Quat::IDENTITY,
        };
        let next = Stamp {
            frame: 11,
            position: Vec3::X * 0.2,
            ..base
        };
        assert!(next.follows(base));
        assert!(!Stamp { frame: 12, ..next }.follows(base));
        assert!(
            !Stamp {
                position: Vec3::Y * 3.,
                ..next
            }
            .follows(base)
        );
        assert!(
            !Stamp {
                rotation: Quat::from_rotation_y(2.),
                ..next
            }
            .follows(base)
        );
        assert!(
            !Stamp {
                viewport: UVec4::ONE,
                ..next
            }
            .follows(base)
        );
        assert!(
            !Stamp {
                lens: Mat4::ZERO,
                ..next
            }
            .follows(base)
        );
        assert!(
            !Stamp {
                image: Some(TextureId::new()),
                ..next
            }
            .follows(base)
        );
    }
}
