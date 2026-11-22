//! Diagnostic only. The normal complete-field receipt remains the publication authority.
use super::{Job, Runtime, receiver::Receiver, view::Published};
use bevy::prelude::*;
use mundus_world::Bounds;
use serde::Deserialize;
use std::{
    fmt::Write,
    sync::{Arc, Mutex},
    time::Instant,
};

#[derive(Resource, Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    First,
    Reference,
}

#[derive(Clone, Copy, PartialEq)]
struct Measurement {
    eye: Entity,
    world: Vec3,
    submitted: Instant,
    expires: Instant,
}

#[derive(Resource, Default, Clone)]
pub(super) struct Focus(Arc<Mutex<Option<Measurement>>>);

pub(super) fn observe_focus(receiver: Res<Receiver>, rt: Res<Runtime>, focus: Res<Focus>) {
    let current = receiver
        .eye()
        .zip(receiver.measured())
        .and_then(|(eye, (world, submitted))| {
            Some(Measurement {
                eye,
                world,
                submitted,
                expires: submitted.checked_add(rt.settings.receiver?.max_age())?,
            })
        });
    *focus.0.lock().unwrap() = current;
}

impl Focus {
    fn matches(&self, measured: Measurement, now: Instant) -> bool {
        now < measured.expires && *self.0.lock().unwrap() == Some(measured)
    }

    pub(super) fn request(
        &self,
        mode: Mode,
        eye: Entity,
        field: Bounds,
        grid: [u32; 3],
    ) -> Option<Request> {
        let measured = (*self.0.lock().unwrap())?;
        if measured.eye != eye || Instant::now() >= measured.expires {
            return None;
        }
        let support = Support::new(field, grid, measured.world)?;
        Some(Request {
            mode,
            measured,
            focus: self.clone(),
            support,
        })
    }
}

struct Support {
    lo: [u32; 3],
    size: [u32; 3],
    grid: [u32; 3],
}

impl Support {
    fn new(bounds: Bounds, grid: [u32; 3], world: Vec3) -> Option<Self> {
        if !world.is_finite() || !bounds.contains(world.to_array()) || grid.contains(&0) {
            return None;
        }
        let low = Vec3::from_array(bounds.min);
        let extent = Vec3::from_array(bounds.max) - low;
        if !extent.is_finite() || extent.min_element() <= 0. {
            return None;
        }
        // Match the volume's centered, inverse world matrix and its shader half-texel clamp.
        let transform = Transform::from_translation(low + extent * 0.5).with_scale(extent);
        let unit = transform.to_matrix().inverse().transform_point3(world) + Vec3::splat(0.5);
        if !unit.is_finite() {
            return None;
        }
        let mut lo = [0; 3];
        let mut size = [1; 3];
        for axis in 0..3 {
            let n = grid[axis];
            let v = (unit[axis] * n as f32 - 0.5).clamp(0., (n - 1) as f32);
            lo[axis] = v.floor() as u32;
            size[axis] = 1 + (v.ceil() as u32 - lo[axis]);
        }
        Some(Self { lo, size, grid })
    }
    fn count(&self) -> u32 {
        self.size.into_iter().product()
    }
    fn uniform(&self) -> [u32; 2] {
        let [x, y, z] = self.lo;
        let [w, h, _] = self.grid;
        let [sx, sy, sz] = self.size.map(|n| n - 1);
        // Bit 3 distinguishes a valid single-texel stencil from disabled ordering.
        [x + w * (y + h * z), 8 | sx | (sy << 1) | (sz << 2)]
    }
}

pub(super) struct Request {
    mode: Mode,
    measured: Measurement,
    focus: Focus,
    support: Support,
}

impl Request {
    pub(super) fn priority_count(&self) -> Option<u32> {
        (self.mode == Mode::First).then(|| self.support.count())
    }
    pub(super) fn uniform(&self) -> [u32; 2] {
        self.support.uniform()
    }
    pub(super) fn readback(
        self: &Arc<Self>,
        job: &Job,
        published: &Published,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        completed: u32,
        total: u32,
    ) {
        let [x, y, z] = self.support.lo;
        let [sx, sy, sz] = self.support.size;
        let [_, gy, gz] = self.support.grid;
        let pitch = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let lobe_bytes = u64::from(pitch) * u64::from(sy) * u64::from(sz);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("receiver stencil f16 receipt"),
            size: lobe_bytes * 6,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        for lobe in 0..6 {
            let mut src = texture.as_image_copy();
            src.origin = wgpu::Origin3d {
                x,
                y: y + (lobe % 2) * gy,
                z: z + (lobe / 2) * gz,
            };
            encoder.copy_texture_to_buffer(
                src,
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: u64::from(lobe) * lobe_bytes,
                        bytes_per_row: Some(pitch),
                        rows_per_image: Some(sy),
                    },
                },
                wgpu::Extent3d {
                    width: sx,
                    height: sy,
                    depth_or_array_layers: sz,
                },
            );
        }
        let request = self.clone();
        let guard = published.clone();
        let owner = job.owner.clone();
        let id = job.id;
        let mapped = buffer.clone();
        let at_encode = Instant::now();
        let current_at_encode = self.focus.matches(self.measured, at_encode);
        encoder.map_buffer_on_submit(&buffer, wgpu::MapMode::Read, .., move |result| {
            if let Err(error) = result {
                warn!("ray_irradiance stencil_read_error generation={id} completed={completed} {error}");
                return;
            }
            let slice = mapped.slice(..);
            let Ok(view) = slice.get_mapped_range() else {
                warn!("ray_irradiance stencil_read_error generation={id} completed={completed} range unavailable");
                return;
            };
            let mut words = String::with_capacity((sx * sy * sz * 6 * 4 * 4) as usize);
            let mut covered = 0;
            let mut lit = 0;
            let mut valid = true;
            for row in view.chunks_exact(pitch as usize) {
                for texel in row[..sx as usize * 8].chunks_exact(8) {
                    let bits: [u16;4] = std::array::from_fn(|i| {
                        u16::from_le_bytes([texel[2*i], texel[2*i+1]])
                    });
                    // Nonnegative, finite binary16 radiance and coverage in [0,1].
                    valid &= bits.into_iter().all(|n| n < 0x7c00) && bits[3] <= 0x3c00;
                    covered += usize::from(bits[3] > 0);
                    lit += usize::from(bits[..3].iter().any(|&n| n > 0));
                    for n in bits {
                        write!(words, "{n:04x}").unwrap();
                    }
                }
            }
            drop(view);
            mapped.unmap();
            let now = Instant::now();
            let current_depth = request.focus.matches(request.measured, now);
            let current_owner = owner.dispatch_current(&guard, id);
            info!("ray_irradiance stencil generation={id} mode={:?} completed={completed} total={total} world={:?} lo={:?} size={:?} current_at_encode={current_at_encode} current_depth={current_depth} current_owner={current_owner} valid={valid} covered={covered} lit={lit} depth_age_us={} map_us={} f16={words}",
                request.mode, request.measured.world, request.support.lo, request.support.size,
                now.duration_since(request.measured.submitted).as_micros(), now.duration_since(at_encode).as_micros());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn original_measurement_cannot_outlive_staleness_or_same_cell_replacement() {
        let focus = Focus::default();
        let now = Instant::now();
        let m = Measurement {
            eye: Entity::PLACEHOLDER,
            world: Vec3::ONE,
            submitted: now,
            expires: now + std::time::Duration::from_millis(6),
        };
        *focus.0.lock().unwrap() = Some(m);
        assert!(focus.matches(m, now));
        assert!(!focus.matches(m, m.expires));
        *focus.0.lock().unwrap() = Some(Measurement {
            world: Vec3::splat(2.),
            ..m
        });
        assert!(!focus.matches(m, now));
        *focus.0.lock().unwrap() = None;
        assert!(!focus.matches(m, now));
    }
    #[test]
    fn clamped_trilinear_support_including_degenerate_axes() {
        let field = Bounds {
            min: [128., 0., -64.],
            max: [192., 64., 0.],
        };
        let grid = [4, 1, 2];
        let near = Support::new(field, grid, Vec3::from_array(field.min)).unwrap();
        assert_eq!(
            (near.lo, near.size, near.uniform()),
            ([0; 3], [1; 3], [0, 8])
        );
        let middle = Support::new(field, grid, Vec3::new(160., 32., -32.)).unwrap();
        assert_eq!(
            (middle.lo, middle.size, middle.uniform()),
            ([1, 0, 0], [2, 1, 2], [1, 13])
        );
        let far = Support::new(field, grid, Vec3::from_array(field.max)).unwrap();
        assert_eq!(
            (far.lo, far.size, far.uniform()),
            ([3, 0, 1], [1; 3], [7, 8])
        );
        assert!(Support::new(field, grid, Vec3::ZERO).is_none());
    }
}
