use super::{Build, Job, Product, Recording, Stage};
use crate::{
    render::shared_updates::{SharedUpdates, micros},
    terrain::ray::TerrainRayKey,
};
use bevy::render::renderer::{RenderContext, RenderQueue};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const CALIBRATION_PROBES: u32 = 64;
const HISTORY_CLASSES: usize = 16;
// Charge all observed dispatch overhead to every proposed 64-probe timing block.
// The margin leaves room for occupancy and scene variation, not a GPU deadline.
const GROUP_HEADROOM: f64 = 2.;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Workload {
    terrain: TerrainRayKey,
    grid: [u32; 3],
    samples: u32,
    domain_extent: [u32; 3],
    field_extent: [u32; 3],
    field_offset: [u32; 3],
    sun_direction: [u32; 3],
    sun_color: [u32; 3],
    illuminance: u32,
    unknown_boxes: usize,
    grass_disjoint: bool,
    horizon_bytes: usize,
}

impl Workload {
    pub fn for_trace(job: &Job, grass_disjoint: bool, textured: bool) -> Option<Self> {
        let room = &job.room;
        let [geometry] = room.products.as_slice() else {
            return None;
        };
        let Product::Terrain(terrain) = &geometry.key else {
            return None;
        };
        if job.owner.spot.is_some() || textured || room.instances.len() != 1 {
            return None;
        }
        let difference =
            |a: [f32; 3], b: [f32; 3]| std::array::from_fn(|axis| (a[axis] - b[axis]).to_bits());
        Some(Self {
            terrain: terrain.clone(),
            grid: job.settings.grid,
            samples: job.settings.rays_per_probe,
            domain_extent: difference(room.domain.max, room.domain.min),
            field_extent: difference(room.bounds.max, room.bounds.min),
            field_offset: difference(room.bounds.min, room.domain.min),
            sun_direction: room.sun.direction.map(f32::to_bits),
            sun_color: room.sun.color.map(f32::to_bits),
            illuminance: room.sun.illuminance.to_bits(),
            unknown_boxes: room.unknown_count(grass_disjoint),
            grass_disjoint,
            horizon_bytes: room.horizon.len(),
        })
    }
}

// Only the small opaque topology for which a whole field was measured on this
// device may use the whole-field hint. Each instance still gets retraced with
// its current transform and the new TLAS, sun, and generation-owned image.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Boxes {
    grid: [u32; 3],
    rays: u32,
    field_extent: [u32; 3],
    domain_extent: [u32; 3],
    sun_axes: [u32; 3],
    instances: Vec<([u32; 3], [u8; 12])>,
}

impl Boxes {
    pub fn for_trace(job: &Job, grouped: bool) -> Option<Self> {
        let room = &job.room;
        if !grouped
            || !job.settings.adaptive_trace_batches
            || job.owner.spot.is_some()
            || job.owner.albedo.is_some()
            || job.owner.uncertain_caster.is_some()
            || !(1..=3).contains(&room.instances.len())
            || !room.unknown.is_empty()
            || !room.horizon.is_empty()
            || !room.terrain_colors.is_empty()
            || !room.corners.is_empty()
            || room.materials.len() != 32 * room.instances.len()
        {
            return None;
        }
        let mut instances = Vec::with_capacity(room.instances.len());
        for (instance, surface) in room.instances.iter().zip(room.materials.chunks_exact(32)) {
            let geometry = room.products.get(instance.product)?;
            let Product::Box(size) = geometry.key else {
                return None;
            };
            // Plain, untextured, opaque diffuse. Bevy's flat box has twelve triangles.
            if surface[12..16] != [0; 4] || geometry.vertices.len() != 12 * 3 * 12 {
                return None;
            }
            instances.push((size, surface[..12].try_into().ok()?));
        }
        instances.sort_unstable();
        let extent = |bounds: mundus_world::Bounds| {
            std::array::from_fn(|i| (bounds.max[i] - bounds.min[i]).to_bits())
        };
        Some(Self {
            grid: job.settings.grid,
            rays: job.settings.rays_per_probe,
            field_extent: extent(room.bounds),
            domain_extent: extent(room.domain),
            sun_axes: room.sun.direction.map(|v| v.abs().to_bits()),
            instances,
        })
    }

    pub fn probe_count(&self) -> u32 {
        self.grid.into_iter().product()
    }

    fn covers(&self, other: &Self) -> bool {
        if self.grid != other.grid
            || self.rays != other.rays
            || self.field_extent != other.field_extent
            || self.domain_extent != other.domain_extent
            || self.sun_axes != other.sun_axes
        {
            return false;
        }
        // Ordered subsequence preserves multiplicity when an edited instance
        // leaves the admitted domain; new geometry/material must first calibrate.
        let mut measured = self.instances.iter();
        other
            .instances
            .iter()
            .all(|instance| measured.any(|candidate| instance == candidate))
    }
}

impl History<Boxes> {
    pub fn full_field_us(&self, workload: &Boxes) -> Option<f64> {
        let mut has_cover = false;
        let mut peak = 0f64;
        for (measured, cost) in &self.recent {
            let covers = measured.covers(workload);
            has_cover |= covers;
            if covers || workload.covers(measured) {
                peak = peak.max(*cost);
            }
        }
        has_cover.then_some(peak)
    }
}

// This history lives with the render device's trace cache. A job-local sample
// can only seed it after timing a full 64-probe block, even though a single
// probe can help calibrate the rest of that particular job.
pub(super) struct History<K> {
    recent: VecDeque<(K, f64)>,
}

impl<K> Default for History<K> {
    fn default() -> Self {
        Self {
            recent: VecDeque::new(),
        }
    }
}

impl<K: Eq> History<K> {
    pub fn cost(&self, workload: &K) -> Option<f64> {
        self.recent
            .iter()
            .find_map(|(key, cost)| (key == workload).then_some(*cost))
    }

    pub fn observe(&mut self, workload: K, count: u32, elapsed: f64) {
        if !(elapsed.is_finite() && elapsed > 0.) {
            return;
        }
        if let Some(index) = self.recent.iter().position(|(key, _)| *key == workload) {
            let entry = self.recent.remove(index).unwrap();
            self.recent.push_back((entry.0, elapsed.max(entry.1)));
        } else if count >= CALIBRATION_PROBES {
            if self.recent.len() == HISTORY_CLASSES {
                self.recent.pop_front();
            }
            self.recent.push_back((workload, elapsed));
        }
    }
}

fn learned_batch(budget_us: u64, group_us: f64, available: u32) -> Option<u32> {
    let groups = (budget_us as f64 / (group_us * GROUP_HEADROOM)) as u32;
    (groups != 0).then(|| groups.saturating_mul(CALIBRATION_PROBES).min(available))
}

#[derive(Clone, Copy)]
struct BatchPlan {
    count: u32,
    predicted: Duration,
    cold: bool,
    learned: bool,
}

struct TraceEstimate {
    available: u32,
    full_field_us: Option<f64>,
    history_us: Option<f64>,
    last_us_per_probe: Option<f64>,
    single_probe_us: Option<f64>,
    cold_probe: Duration,
}

impl TraceEstimate {
    fn single_probe_floor(&self) -> Duration {
        self.single_probe_us
            .and_then(prediction)
            .unwrap_or(self.cold_probe)
    }

    fn minimum(&self) -> Duration {
        let block = self
            .history_us
            .and_then(prediction)
            .unwrap_or(Duration::MAX);
        let field = self
            .full_field_us
            .and_then(prediction)
            .unwrap_or(Duration::MAX);
        let single = self.last_us_per_probe.map_or(self.cold_probe, |per_probe| {
            prediction(per_probe)
                .unwrap_or(Duration::MAX)
                .max(self.single_probe_floor())
        });
        single.min(block).min(field)
    }

    fn batch(&self, limit: Duration) -> Option<BatchPlan> {
        if limit.is_zero() || self.available == 0 {
            return None;
        }
        if let Some(predicted) = self
            .full_field_us
            .and_then(prediction)
            .filter(|&cost| cost <= limit)
        {
            return Some(BatchPlan {
                count: self.available,
                predicted,
                cold: false,
                learned: true,
            });
        }
        if let Some(block) = self.history_us.and_then(prediction) {
            let groups = (limit.as_nanos() / block.as_nanos())
                .min(u128::from(self.available.div_ceil(CALIBRATION_PROBES)))
                as u32;
            if groups > 0 {
                return Some(BatchPlan {
                    count: self
                        .available
                        .min(groups.saturating_mul(CALIBRATION_PROBES)),
                    predicted: block * groups,
                    cold: false,
                    learned: true,
                });
            }
        }
        if let Some(per_probe) = self.last_us_per_probe {
            let unit = prediction(per_probe)?;
            let minimum = unit.max(self.single_probe_floor());
            let extra = limit.checked_sub(minimum)?;
            let more =
                (extra.as_nanos() / unit.as_nanos()).min(u128::from(self.available - 1)) as u32;
            return Some(BatchPlan {
                count: 1 + more,
                predicted: minimum + unit * more,
                cold: false,
                learned: false,
            });
        }
        (self.cold_probe <= limit).then_some(BatchPlan {
            count: 1,
            predicted: self.cold_probe,
            cold: true,
            learned: false,
        })
    }
}

fn prediction(measured_us: f64) -> Option<Duration> {
    let ns = (measured_us * GROUP_HEADROOM * 1000.).ceil();
    (ns > 0. && ns < u64::MAX as f64).then(|| Duration::from_nanos(ns as u64))
}

fn take_completed_sample(
    pending_count: &mut u32,
    sample: &Mutex<Option<Result<f64, String>>>,
) -> Option<(u32, Result<f64, String>)> {
    let completed = sample.lock().unwrap().take()?;
    Some((std::mem::take(pending_count), completed))
}

#[derive(Clone, Copy)]
pub(super) struct BatchStamp {
    generation: u64,
    batch: u32,
    first_probe: u32,
    pub probes: u32,
    groups: u32,
    trace_origin: Instant,
    encoded: Instant,
    admission: Option<(u32, BatchPlan)>,
}

impl BatchStamp {
    pub fn timing_error(self, reason: impl std::fmt::Display) -> String {
        if let Some((app_frame, _)) = self.admission {
            bevy::log::warn!(app_frame, generation = self.generation, batch = self.batch,
                %reason, "lighting trace GPU timing invalid");
        }
        reason.to_string()
    }

    pub fn report(self, bytes: &[u8], us_per_tick: f64, local_us: u64) -> Result<f64, String> {
        let (begin, end) = ticks(bytes);
        bevy::log::debug!(
            "ray_irradiance batch generation={} batch={} first_probe={} probes={} groups={} gpu_begin={} gpu_end={} ns_per_tick={} encoded_us={} mapped_us={}",
            self.generation,
            self.batch,
            self.first_probe,
            self.probes,
            self.groups,
            begin,
            end,
            us_per_tick * 1000.,
            self.encoded.duration_since(self.trace_origin).as_micros(),
            self.trace_origin.elapsed().as_micros()
        );
        if self.admission.is_some()
            && (begin == 0 || end <= begin || !us_per_tick.is_finite() || us_per_tick <= 0.)
        {
            return Err(
                self.timing_error("missing or invalid GI GPU timestamp pair or tick period")
            );
        }
        let actual_us = end.wrapping_sub(begin) as f64 * us_per_tick;
        if let Some((app_frame, plan)) = self.admission {
            bevy::log::info!(
                app_frame,
                generation = self.generation,
                batch = self.batch,
                cold = plan.cold,
                probes = self.probes,
                predicted_us = micros(plan.predicted),
                actual_us,
                "lighting trace GPU receipt"
            );
            if self.probes == 1 && actual_us > local_us as f64 {
                return Err(format!(
                    "indivisible GI probe cost {actual_us:.2} μs exceeded the local ceiling of {local_us} μs"
                ));
            }
        }
        Ok(actual_us)
    }
}

pub(super) struct Trace {
    pub ray_workgroups: bool,
    pub boxes: Option<Boxes>,
    pub calibrated_us: Option<f64>,
    pub albedo: Option<wgpu::Buffer>,
    pub build: Build,
    pub counts: wgpu::Buffer,
    pub batches: u32,
    pub total_us: f64,
    pub peak_us: f64,
    pub first_us: f64,
    pub max_probes: u32,
    pub first_learned: bool,
    pub first_batch_probes: u32,
    pub first_encode: Option<Instant>,
    pub last_encode: Option<Instant>,
    pub workload: Option<Workload>,
    pub final_stamp: Option<BatchStamp>,
    group: wgpu::BindGroup,
    params: wgpu::Buffer,
    times: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    read: wgpu::Buffer,
    sample: Arc<Mutex<Option<Result<f64, String>>>>,
    next: u32,
    last_count: u32,
    us_per_probe: Option<f64>,
    single_probe_us: Option<f64>,
}

impl Trace {
    pub fn new(
        raw: &wgpu::Device,
        build: Build,
        group: wgpu::BindGroup,
        params: wgpu::Buffer,
        counts: wgpu::Buffer,
        albedo: Option<wgpu::Buffer>,
        ray_workgroups: bool,
        workload: Option<Workload>,
        boxes: Option<Boxes>,
        calibrated_us: Option<f64>,
    ) -> Self {
        let buffer = |label, usage| {
            raw.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: 16,
                usage,
                mapped_at_creation: false,
            })
        };
        Self {
            ray_workgroups,
            boxes,
            calibrated_us,
            albedo,
            build,
            counts,
            group,
            params,
            batches: 0,
            total_us: 0.,
            peak_us: 0.,
            first_us: 0.,
            max_probes: 0,
            first_learned: false,
            first_batch_probes: 0,
            first_encode: None,
            last_encode: None,
            workload,
            final_stamp: None,
            next: 0,
            last_count: 0,
            us_per_probe: None,
            single_probe_us: None,
            sample: Arc::default(),
            times: raw.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("probe batch time"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            }),
            resolve: buffer(
                "probe batch time resolve",
                wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            ),
            read: buffer(
                "probe batch time readback",
                wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            ),
        }
    }

    pub fn serial(&self) -> u64 {
        self.build.serial
    }

    pub fn copy_final_timestamp(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        read: &wgpu::Buffer,
        offset: u64,
    ) {
        encoder.copy_buffer_to_buffer(&self.resolve, 0, read, offset, 16);
    }

    pub fn step(
        &mut self,
        job: &Job,
        raw: &wgpu::Device,
        ctx: &mut RenderContext,
        queue: &RenderQueue,
        pipeline: &wgpu::ComputePipeline,
        history: &Mutex<History<Workload>>,
        recording: &mut Recording,
        shared: Option<&mut SharedUpdates>,
    ) -> Result<bool, String> {
        if self.last_count > 0 {
            let Some((completed, sample)) =
                take_completed_sample(&mut self.last_count, &self.sample)
            else {
                return Ok(false);
            };
            let elapsed = sample?;
            if self.batches == 1 {
                self.first_us = elapsed;
            }
            self.total_us += elapsed;
            self.peak_us = self.peak_us.max(elapsed);
            self.us_per_probe = Some(elapsed.max(0.001) / f64::from(completed));
            if shared.is_some() && completed == 1 {
                self.single_probe_us = Some(
                    self.single_probe_us
                        .unwrap_or_default()
                        .max(elapsed.max(0.001)),
                );
            }
            if let Some(workload) = &self.workload {
                history
                    .lock()
                    .unwrap()
                    .observe(workload.clone(), completed, self.peak_us);
            }
        }
        let total: u32 = job.settings.grid.into_iter().product();
        if self.next == total {
            return Ok(true);
        }
        let probes_per_group = if self.ray_workgroups { 1 } else { 64 };
        let max_dispatch = raw
            .limits()
            .max_compute_workgroups_per_dimension
            .saturating_mul(probes_per_group);
        let available = (total - self.next).min(max_dispatch);
        let budget = job.settings.gpu_budget_us;
        let history_us = self
            .workload
            .as_ref()
            .and_then(|key| history.lock().unwrap().cost(key));
        // A previous completed *whole grid* (including all dispatch overhead)
        // cost at most half the configured budget. Never combine it with BLAS
        // or TLAS in their build encoder, or split at a device workgroup limit.
        let full_field_us = self.calibrated_us.filter(|&us| {
            self.batches == 0 && available == total && us * GROUP_HEADROOM <= budget.min(650) as f64
        });
        let (count, learned, admission) = if let Some(updates) = shared {
            let estimate = TraceEstimate {
                available,
                full_field_us,
                history_us,
                last_us_per_probe: self.us_per_probe,
                single_probe_us: self.single_probe_us,
                cold_probe: updates.cold_probe_cost(),
            };
            let local = Duration::from_micros(budget);
            let minimum = estimate.minimum();
            if minimum > local {
                bevy::log::warn!(
                    app_frame = updates.frame(),
                    generation = job.id,
                    minimum_us = micros(minimum),
                    local_us = budget,
                    "lighting trace minimum exceeds local budget"
                );
                return Err(format!(
                    "smallest calibrated GI batch estimate {:.2} μs exceeded the local ceiling of {budget} μs",
                    micros(minimum)
                ));
            }
            let grant = updates.trace_grant(job.id, minimum).min(local);
            let Some(plan) = estimate.batch(grant) else {
                return Ok(false);
            };
            updates.charge_trace(plan.predicted);
            (plan.count, plan.learned, Some((updates.frame(), plan)))
        } else {
            let learned = full_field_us.map(|_| total).or_else(|| {
                history_us.and_then(|group_us| learned_batch(budget, group_us, available))
            });
            (
                learned.unwrap_or_else(|| batch_size(budget, self.us_per_probe, available)),
                learned.is_some(),
                None,
            )
        };
        let encoder = ctx.command_encoder();
        let now = Instant::now();
        if self.batches == 0 {
            self.first_learned = learned;
            self.first_batch_probes = count;
            self.first_encode = Some(now);
        }
        self.last_encode = Some(now);
        let end = self.next + count;
        let mut range = [0; 8];
        range[..4].copy_from_slice(&self.next.to_le_bytes());
        range[4..].copy_from_slice(&end.to_le_bytes());
        queue.write_buffer(&self.params, 64, &range);
        recording.range_upload(range.len());
        let trace = recording.begin(encoder, Stage::Trace, job.id);
        encoder.write_timestamp(&self.times, 0);
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("room diffuse probes"),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &self.group, &[]);
        pass.dispatch_workgroups(count.div_ceil(probes_per_group), 1, 1);
        drop(pass);
        encoder.write_timestamp(&self.times, 1);
        if let Some(span) = trace {
            span.end(encoder);
        }
        let transfer = recording.begin(encoder, Stage::TraceTransfer, job.id);
        encoder.resolve_query_set(&self.times, 0..2, &self.resolve, 0);
        self.max_probes = self.max_probes.max(count);
        self.batches += 1;
        let stamp = BatchStamp {
            generation: job.id,
            batch: self.batches,
            first_probe: self.next,
            probes: count,
            groups: count.div_ceil(probes_per_group),
            trace_origin: self.first_encode.unwrap(),
            encoded: now,
            admission,
        };
        self.next = end;
        if job.settings.adaptive_trace_batches && end == total {
            // Final counts and timestamps can be copied in this encoder after the
            // dispatch. The aggregate receipt is the only map on this path.
            if let Some(span) = transfer {
                span.end(encoder);
            }
            self.final_stamp = Some(stamp);
            return Ok(true);
        }
        encoder.copy_buffer_to_buffer(&self.resolve, 0, &self.read, 0, 16);
        if let Some(span) = transfer {
            span.end(encoder);
        }
        let mapped = self.read.clone();
        let sample = self.sample.clone();
        let us = f64::from(queue.get_timestamp_period()) / 1000.;
        encoder.map_buffer_on_submit(&self.read, wgpu::MapMode::Read, .., move |result| {
            let elapsed = result.map_err(|e| stamp.timing_error(e)).and_then(|()| {
                let bytes = mapped
                    .slice(..)
                    .get_mapped_range()
                    .map_err(|e| stamp.timing_error(e))?;
                let elapsed = stamp.report(&bytes, us, budget);
                drop(bytes);
                mapped.unmap();
                elapsed
            });
            *sample.lock().unwrap() = Some(elapsed);
        });
        self.last_count = count;
        Ok(false)
    }
}

fn ticks(bytes: &[u8]) -> (u64, u64) {
    let first = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let last = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    (first, last)
}

fn batch_size(budget_us: u64, us_per_probe: Option<f64>, available: u32) -> u32 {
    us_per_probe
        .map_or(1, |cost| (budget_us as f64 / cost) as u32)
        .clamp(1, available)
}

#[cfg(test)]
mod tests {
    use super::{
        BatchStamp, Boxes, History, TraceEstimate, Workload, batch_size, learned_batch,
        take_completed_sample,
    };
    use crate::{
        rtgi::{Job, Owner, Settings, scene},
        terrain::ray::{TerrainRayKey, TerrainRayTile},
    };
    use bevy::{camera::visibility::RenderLayers, prelude::*};
    use mundus_world::{Bounds, Sun, TerrainTile};
    use std::{sync::Mutex, time::Duration};

    #[test]
    fn trace_budget_denial_is_a_real_non_dispatch_even_for_cold_and_one_probe() {
        let us = Duration::from_micros;
        let mut estimate = TraceEstimate {
            available: 64,
            full_field_us: None,
            history_us: None,
            last_us_per_probe: None,
            single_probe_us: None,
            cold_probe: us(60),
        };
        assert!(estimate.batch(Duration::ZERO).is_none());
        assert!(estimate.batch(us(59)).is_none());
        let cold = estimate.batch(us(60)).unwrap();
        assert!(cold.cold);
        assert_eq!((cold.count, cold.predicted), (1, us(60)));

        let sample = Mutex::new(None);
        let mut pending = cold.count;
        assert!(take_completed_sample(&mut pending, &sample).is_none());
        assert_eq!(pending, 1);
        *sample.lock().unwrap() = Some(Ok(20.));
        let (_, elapsed) = take_completed_sample(&mut pending, &sample).unwrap();
        let elapsed = elapsed.unwrap();
        estimate.last_us_per_probe = Some(elapsed);
        estimate.single_probe_us = Some(elapsed);
        assert!(estimate.batch(us(39)).is_none());
        assert_eq!(pending, 0);
        assert_eq!(estimate.batch(us(80)).unwrap().count, 2);
    }

    #[test]
    fn trace_budget_preserves_calibrated_cost_and_available_dispatch_range() {
        let us = Duration::from_micros;
        let mut estimate = TraceEstimate {
            available: 65,
            full_field_us: None,
            history_us: Some(36.),
            last_us_per_probe: None,
            single_probe_us: None,
            cold_probe: us(100),
        };
        assert!(estimate.batch(us(71)).is_none());
        let one_block = estimate.batch(us(143)).unwrap();
        assert_eq!((one_block.count, one_block.predicted), (64, us(72)));
        let two_blocks = estimate.batch(us(144)).unwrap();
        assert_eq!((two_blocks.count, two_blocks.predicted), (65, us(144)));
        estimate.full_field_us = Some(24.);
        assert_eq!(estimate.minimum(), us(48));
        assert_eq!(estimate.batch(us(48)).unwrap().count, 65);
    }

    #[test]
    fn trace_budget_can_calibrate_one_probe_when_the_historical_block_is_too_large() {
        let us = Duration::from_micros;
        let estimate = TraceEstimate {
            available: 128,
            full_field_us: None,
            history_us: Some(180.),
            last_us_per_probe: None,
            single_probe_us: None,
            cold_probe: us(80),
        };
        assert_eq!(estimate.minimum(), us(80));
        assert!(estimate.batch(us(79)).is_none());
        let single = estimate.batch(us(300)).unwrap();
        assert_eq!(
            (single.count, single.predicted, single.cold),
            (1, us(80), true)
        );
    }

    #[test]
    fn trace_budget_requires_submission_overhead_for_ranges_after_a_learned_batch() {
        let us = Duration::from_micros;
        let estimate = TraceEstimate {
            available: 64,
            full_field_us: None,
            history_us: Some(120.),
            last_us_per_probe: Some(1.),
            single_probe_us: None,
            cold_probe: us(47),
        };
        assert_eq!(estimate.minimum(), us(47));
        assert!(estimate.batch(us(4)).is_none());
        let batch = estimate.batch(us(49)).unwrap();
        assert_eq!((batch.count, batch.predicted), (2, us(49)));
    }

    fn terrain_job() -> Job {
        let bounds = Bounds {
            min: [0., 0., 0.],
            max: [64., 64., 64.],
        };
        Job {
            id: 1,
            owner: Owner {
                mounted_skin_root: None,
                skin_pose: None,
                spot: None,
                draws: None,
                albedo: None,
                uncertain_caster: None,
                exterior_revision: 1,
                space: "exterior".into(),
                revision: 1,
                crossing: 0,
                layers: RenderLayers::layer(1),
                eye: Entity::PLACEHOLDER,
            },
            settings: Settings::default(),
            room: scene::Room {
                exact_shadow_pages: false,
                products: vec![scene::Geometry {
                    key: scene::Product::Terrain(TerrainRayKey {
                        space: "exterior".into(),
                        root: Entity::PLACEHOLDER,
                        room_revision: 1,
                        tile: TerrainRayTile::Overview {
                            tile: TerrainTile {
                                level: 3,
                                coord: [1, 8],
                            },
                            stitch_mask: 4,
                        },
                        generation: 2,
                        edit_epoch: 0,
                        material: default(),
                    }),
                    vertices: vec![],
                    first_face: 0,
                }],
                instances: vec![scene::Instance {
                    product: 0,
                    transform: [0.; 12],
                }],
                normals: vec![],
                materials: vec![],
                sun: Sun {
                    direction: [0.76, -0.37, 0.53],
                    color: [1.; 3],
                    illuminance: 1000.,
                    shadows: true,
                    shadow_distance: 10_000.,
                },
                bounds,
                domain: bounds,
                world: bounds,
                terrain_colors: vec![],
                unknown: vec![0; 320],
                grass_boxes: 9,
                horizon: vec![0; 256],
                corners: vec![],
            },
            atlas: default(),
            physical: default(),
            receipt: default(),
        }
    }

    #[test]
    fn small_box_history_requires_complete_comparable_device_measurements() {
        let mut job = terrain_job();
        job.settings.adaptive_trace_batches = true;
        job.room.unknown.clear();
        job.room.grass_boxes = 0;
        job.room.horizon.clear();
        job.room.products[0].key = scene::Product::Box([1f32.to_bits(); 3]);
        job.room.products[0].vertices.resize(12 * 3 * 12, 0);
        job.room.materials.resize(32, 0);
        let one = Boxes::for_trace(&job, true).unwrap();
        assert!(Boxes::for_trace(&job, false).is_none());
        job.room.instances.push(scene::Instance {
            product: 0,
            transform: [0.; 12],
        });
        job.room.materials.resize(64, 0);
        let two = Boxes::for_trace(&job, true).unwrap();
        let mut history = History::default();
        history.observe(one.clone(), 256, 78.);
        assert_eq!(history.full_field_us(&two), None);
        history.observe(two.clone(), 256, 96.);
        assert_eq!(history.full_field_us(&one), Some(96.));
        history.observe(one, 256, 330.);
        assert_eq!(history.full_field_us(&two), Some(330.));
        job.room.materials[0] = 42;
        assert_eq!(
            history.full_field_us(&Boxes::for_trace(&job, true).unwrap()),
            None
        );
        job.room.materials[12] = 5;
        assert!(Boxes::for_trace(&job, true).is_none());
        job.room.materials[12] = 0;
        job.room.unknown.resize(32, 0);
        assert!(Boxes::for_trace(&job, true).is_none());
        job.room.unknown.clear();
        job.room.products[0].key = scene::Product::MaskedMesh(0);
        assert!(Boxes::for_trace(&job, true).is_none());
    }

    #[test]
    fn no_reuse_for_different_cut_shader_rays_or_unknown_geometry() {
        let mut job = terrain_job();
        let original = Workload::for_trace(&job, true, false).unwrap();
        let mut history = History::default();
        history.observe(original.clone(), 69, 72.7);
        assert_eq!(history.cost(&original), Some(72.7));
        assert_ne!(
            Workload::for_trace(&job, false, false),
            Some(original.clone())
        );
        assert!(Workload::for_trace(&job, true, true).is_none());

        job.settings.rays_per_probe *= 2;
        assert!(
            history
                .cost(&Workload::for_trace(&job, true, false).unwrap())
                .is_none()
        );
        job.settings.rays_per_probe /= 2;
        let scene::Product::Terrain(key) = &mut job.room.products[0].key else {
            unreachable!()
        };
        key.generation += 1;
        assert!(
            history
                .cost(&Workload::for_trace(&job, true, false).unwrap())
                .is_none()
        );

        job.room.instances.push(scene::Instance {
            product: 0,
            transform: [0.; 12],
        });
        assert!(Workload::for_trace(&job, true, false).is_none());
    }

    #[test]
    fn batch_timestamp_decoding_matches_aggregate_receipt_ticks() {
        let ticks = [u64::MAX - 1, 3].map(u64::to_le_bytes).concat();
        let now = std::time::Instant::now();
        let stamp = BatchStamp {
            generation: 1,
            batch: 1,
            first_probe: 0,
            probes: 1,
            groups: 1,
            trace_origin: now,
            encoded: now,
            admission: None,
        };
        assert_eq!(stamp.report(&ticks, 0.5, 2).unwrap(), 2.5);
        let stamp = BatchStamp {
            admission: Some((
                1,
                super::BatchPlan {
                    count: 1,
                    predicted: Duration::from_micros(2),
                    cold: true,
                    learned: false,
                },
            )),
            ..stamp
        };
        for pair in [[0, 5], [4, 4], [5, 4], [u64::MAX - 1, 3]] {
            let ticks = pair.map(u64::to_le_bytes).concat();
            assert!(stamp.report(&ticks, 0.5, 3).is_err());
        }
        let ticks = [1_u64, 6].map(u64::to_le_bytes).concat();
        assert!(stamp.report(&ticks, 0., 3).is_err());
        assert!(stamp.report(&ticks, f64::NAN, 3).is_err());
        assert!(stamp.report(&ticks, 0.5, 2).is_err());
        assert_eq!(stamp.report(&ticks, 0.5, 3).unwrap(), 2.5);
    }

    #[test]
    fn adaptive_trace_is_opt_in_through_viewer_settings() {
        let defaults: Settings = serde_json::from_str("{}").unwrap();
        assert!(!defaults.adaptive_trace_batches);
        assert!(!defaults.ray_workgroups);
        let grouped: Settings = serde_json::from_str(r#"{"ray_workgroups":true}"#).unwrap();
        assert!(grouped.ray_workgroups);
        assert!(!grouped.adaptive_trace_batches);
        let enabled: Settings = serde_json::from_str(r#"{"adaptive_trace_batches":true}"#).unwrap();
        assert!(enabled.adaptive_trace_batches);
        assert_eq!(enabled.gpu_budget_us, defaults.gpu_budget_us);
    }

    #[test]
    fn cold_workload_needs_populated_hardware_group_before_reuse() {
        let mut history = History::default();
        history.observe(1, 1, 39.94);
        history.observe(1, 63, 72.70);
        assert_eq!(history.cost(&1), None);
        history.observe(1, 69, 72.70);
        assert_eq!(history.cost(&1), Some(72.70));
        assert_eq!(history.cost(&2), None);
        assert_eq!(learned_batch(300, 72.70, 108), Some(108));
        assert_eq!(learned_batch(291, 72.70, 128), Some(128));
        assert_eq!(learned_batch(290, 72.70, 128), Some(64));
    }

    #[test]
    fn overruns_increase_conservative_cost_even_after_partial_batches() {
        let mut history = History::default();
        history.observe(1, 64, 72.70);
        history.observe(1, 1, 301.06);
        history.observe(1, 64, 72.);
        assert_eq!(history.cost(&1), Some(301.06));
        assert_eq!(learned_batch(300, 301.06, 108), None);
    }

    #[test]
    fn learned_ranges_are_bounded_by_available_probes_and_dispatch_geometry() {
        assert_eq!(learned_batch(300, 76.80, 108), Some(64));
        assert_eq!(learned_batch(300, 76.80, 19), Some(19));
        assert_eq!(learned_batch(10_000, 72.70, 5), Some(5));
        assert_eq!(learned_batch(1, 72.70, 108), None);
    }
    #[test]
    fn measured_trace_time_sets_the_next_batch() {
        assert_eq!(batch_size(400, None, 500), 1);
        assert_eq!(batch_size(400, Some(8.), 500), 50);
        assert_eq!(batch_size(400, Some(800.), 500), 1);
        assert_eq!(batch_size(400, Some(1.), 3), 3);
    }
}
