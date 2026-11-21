use super::{Build, Job};
use bevy::render::renderer::RenderQueue;
use std::sync::{Arc, Mutex};

pub(super) struct Trace {
    pub albedo: Option<wgpu::Buffer>,
    pub build: Build,
    pub counts: wgpu::Buffer,
    pub batches: u32,
    pub total_us: f64,
    pub peak_us: f64,
    pub first_us: f64,
    pub max_probes: u32,
    group: wgpu::BindGroup,
    params: wgpu::Buffer,
    times: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    read: wgpu::Buffer,
    sample: Arc<Mutex<Option<Result<f64, String>>>>,
    next: u32,
    last_count: u32,
    us_per_probe: Option<f64>,
}

impl Trace {
    pub fn new(
        raw: &wgpu::Device,
        build: Build,
        group: wgpu::BindGroup,
        params: wgpu::Buffer,
        counts: wgpu::Buffer,
        albedo: Option<wgpu::Buffer>,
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
            next: 0,
            last_count: 0,
            us_per_probe: None,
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

    pub fn step(
        &mut self,
        job: &Job,
        raw: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        queue: &RenderQueue,
        pipeline: &wgpu::ComputePipeline,
    ) -> Result<bool, String> {
        if self.last_count > 0 {
            let Some(sample) = self.sample.lock().unwrap().take() else {
                return Ok(false);
            };
            let elapsed = sample?;
            if self.batches == 1 {
                self.first_us = elapsed;
            }
            self.total_us += elapsed;
            self.peak_us = self.peak_us.max(elapsed);
            self.us_per_probe = Some(elapsed.max(0.001) / f64::from(self.last_count));
        }
        let total: u32 = job.settings.grid.into_iter().product();
        if self.next == total {
            return Ok(true);
        }
        // Calibrate the actual room first. Each subsequent dispatch fits the previous
        // measured throughput to this job's GPU-time budget. A probe is indivisible.
        let remaining = total - self.next;
        let max_dispatch = raw
            .limits()
            .max_compute_workgroups_per_dimension
            .saturating_mul(64);
        let count = batch_size(
            job.settings.gpu_budget_us,
            self.us_per_probe,
            remaining.min(max_dispatch),
        );
        let end = self.next + count;
        let mut range = [0; 8];
        range[..4].copy_from_slice(&self.next.to_le_bytes());
        range[4..].copy_from_slice(&end.to_le_bytes());
        queue.write_buffer(&self.params, 64, &range);
        encoder.write_timestamp(&self.times, 0);
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("room diffuse probes"),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &self.group, &[]);
        pass.dispatch_workgroups(count.div_ceil(64), 1, 1);
        drop(pass);
        encoder.write_timestamp(&self.times, 1);
        encoder.resolve_query_set(&self.times, 0..2, &self.resolve, 0);
        encoder.copy_buffer_to_buffer(&self.resolve, 0, &self.read, 0, 16);
        let mapped = self.read.clone();
        let sample = self.sample.clone();
        let us = f64::from(queue.get_timestamp_period()) / 1000.;
        encoder.map_buffer_on_submit(&self.read, wgpu::MapMode::Read, .., move |result| {
            let elapsed = result.map_err(|e| e.to_string()).and_then(|()| {
                let bytes = mapped
                    .slice(..)
                    .get_mapped_range()
                    .map_err(|e| e.to_string())?;
                let first = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                let last = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                drop(bytes);
                mapped.unmap();
                Ok(last.wrapping_sub(first) as f64 * us)
            });
            *sample.lock().unwrap() = Some(elapsed);
        });
        self.last_count = count;
        self.max_probes = self.max_probes.max(count);
        self.next = end;
        self.batches += 1;
        Ok(false)
    }
}

fn batch_size(budget_us: u64, us_per_probe: Option<f64>, available: u32) -> u32 {
    us_per_probe
        .map_or(1, |cost| (budget_us as f64 / cost) as u32)
        .clamp(1, available)
}

#[cfg(test)]
mod tests {
    use super::batch_size;
    #[test]
    fn measured_trace_time_sets_the_next_batch() {
        assert_eq!(batch_size(400, None, 500), 1);
        assert_eq!(batch_size(400, Some(8.), 500), 50);
        assert_eq!(batch_size(400, Some(800.), 500), 1);
        assert_eq!(batch_size(400, Some(1.), 3), 3);
    }
}
