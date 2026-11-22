use super::staged::Stage;
use bevy::prelude::*;
use bevy::render::{
    render_resource::Buffer,
    renderer::{RenderContext, RenderDevice, RenderQueue},
};
use wgpu::{BufferDescriptor, BufferUsages as U};

struct Kernel {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
}
impl Kernel {
    fn new(device: &wgpu::Device, label: &str, shader: &str, entry: &str) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(shader.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: None,
            module: &shader,
            entry_point: Some(entry),
            compilation_options: default(),
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        Self { pipeline, layout }
    }
    fn dispatch(
        &self,
        ctx: &mut RenderContext,
        label: &str,
        entries: &[(u32, wgpu::BindingResource)],
        work: UVec2,
        times: Option<(&wgpu::QuerySet, u32)>,
    ) {
        let entries: Vec<_> = entries
            .iter()
            .map(|(i, r)| wgpu::BindGroupEntry {
                binding: *i,
                resource: r.clone(),
            })
            .collect();
        let bindings =
            ctx.render_device()
                .wgpu_device()
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(label),
                    layout: &self.layout,
                    entries: &entries,
                });
        let mut pass = ctx
            .command_encoder()
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(label),
                timestamp_writes: times.map(|(query_set, start)| {
                    wgpu::ComputePassTimestampWrites {
                        query_set,
                        beginning_of_pass_write_index: Some(start),
                        end_of_pass_write_index: Some(start + 1),
                    }
                }),
            });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bindings, &[]);
        pass.dispatch_workgroups(work.x, work.y, 1);
    }
}

pub(super) struct Device {
    split: Option<Split>,
    tiles: Kernel,
    groups: Kernel,
    view: Buffer,
    candidates: Buffer,
    minima: Buffer,
    args: Buffer,
    times: Option<(wgpu::QuerySet, Buffer)>,
}
struct Split {
    project: Kernel,
    classify: Kernel,
    regions: Buffer,
    early_args: Buffer,
    descriptors: Buffer,
    bins: Buffer,
    revisions: Vec<u64>,
}
#[derive(Default, Debug)]
pub(super) struct Upload {
    pub bytes: u64,
    pub calls: u32,
    pub cpu: std::time::Duration,
    pub resident_bytes: u64,
}
#[derive(Clone, Copy)]
pub(super) struct Work {
    tiles: UVec2,
    groups: UVec2,
}
fn buffer(device: &RenderDevice, label: &str, n: u64, usage: U) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some(label),
        size: n,
        usage,
        mapped_at_creation: false,
    })
}
impl Device {
    pub(super) fn supports_projection(&self) -> bool {
        self.split.is_some()
    }
    pub fn new(device: &RenderDevice, split: bool) -> Self {
        Self {
            split: (split && device.limits().max_storage_buffers_per_shader_stage >= 4).then(
                || Split {
                    project: Kernel::new(
                        device.wgpu_device(),
                        "project current static bounds",
                        include_str!("groups.wgsl"),
                        "project",
                    ),
                    classify: Kernel::new(
                        device.wgpu_device(),
                        "classify projected static bounds",
                        include_str!("groups.wgsl"),
                        "classify",
                    ),
                    regions: buffer(device, "current projected static bounds", 24, U::STORAGE),
                    early_args: buffer(
                        device,
                        "early-only indexed arguments",
                        20,
                        U::STORAGE | U::INDIRECT | U::COPY_SRC,
                    ),
                    descriptors: buffer(
                        device,
                        "resident static bounds",
                        32,
                        U::STORAGE | U::COPY_DST,
                    ),
                    bins: buffer(
                        device,
                        "current indexed mesh bins",
                        8,
                        U::STORAGE | U::COPY_DST,
                    ),
                    revisions: Vec::new(),
                },
            ),
            times: device
                .features()
                .contains(wgpu::Features::TIMESTAMP_QUERY)
                .then(|| {
                    (
                        device
                            .wgpu_device()
                            .create_query_set(&wgpu::QuerySetDescriptor {
                                label: Some("static group GPU duration"),
                                ty: wgpu::QueryType::Timestamp,
                                count: 6,
                            }),
                        buffer(
                            device,
                            "static group GPU duration",
                            48,
                            U::QUERY_RESOLVE | U::COPY_SRC,
                        ),
                    )
                }),
            tiles: Kernel::new(
                device.wgpu_device(),
                "static group depth minima",
                include_str!("tiles.wgsl"),
                "main",
            ),
            groups: Kernel::new(
                device.wgpu_device(),
                "static group visibility",
                include_str!("groups.wgsl"),
                "main",
            ),
            view: buffer(
                device,
                "static group current view",
                80,
                U::UNIFORM | U::COPY_DST,
            ),
            candidates: buffer(
                device,
                "static group bounds and ranges",
                48,
                U::STORAGE | U::COPY_DST,
            ),
            minima: buffer(device, "static group tile minima", 4, U::STORAGE),
            args: buffer(
                device,
                "static group indexed arguments",
                20,
                U::STORAGE | U::INDIRECT | U::COPY_SRC,
            ),
        }
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "The current depth pass and its ready rows are a single dispatch"
    )]
    pub fn encode(
        &mut self,
        ctx: &mut RenderContext,
        queue: &RenderQueue,
        depth: &wgpu::TextureView,
        p: Mat4,
        size: UVec2,
        candidates: &[u8],
        sample: bool,
    ) -> Option<(Buffer, Option<Buffer>)> {
        let work = self.upload(ctx, queue, p, size, candidates, None)?;
        Some(self.classify(ctx, depth, work, None, sample))
    }
    pub fn upload(
        &mut self,
        ctx: &mut RenderContext,
        queue: &RenderQueue,
        p: Mat4,
        size: UVec2,
        candidates: &[u8],
        project_sample: Option<(bool, &[u8])>,
    ) -> Option<Work> {
        let device = ctx.render_device();
        let limits = device.limits();
        let count =
            u32::try_from(candidates.len() / if project_sample.is_some() { 8 } else { 48 }).ok()?;
        let tiles = UVec2::new(size.x.div_ceil(8), size.y.div_ceil(8));
        let groups = UVec2::new(count.div_ceil(64), 1);
        if count == 0
            || tiles.max_element().max(groups.x) > limits.max_compute_workgroups_per_dimension
        {
            return None;
        }
        for (buf, n) in [
            (&mut self.candidates, candidates.len() as u64),
            (
                &mut self.minima,
                u64::from(tiles.x) * u64::from(tiles.y) * 4,
            ),
            (&mut self.args, u64::from(count) * 20),
        ] {
            if n > limits.max_storage_buffer_binding_size || n > limits.max_buffer_size {
                return None;
            }
            if buf.size() < n {
                *buf = buffer(
                    device,
                    "static group work buffer",
                    n.next_power_of_two()
                        .min(limits.max_storage_buffer_binding_size)
                        .min(limits.max_buffer_size),
                    buf.usage(),
                );
            }
        }
        if let Some((_, bins)) = project_sample {
            let split = self.split.as_mut()?;
            for (buf, n) in [
                (&mut split.regions, u64::from(count) * 48),
                (&mut split.early_args, u64::from(count) * 20),
                (&mut split.bins, bins.len() as u64),
            ] {
                if n > limits.max_storage_buffer_binding_size || n > limits.max_buffer_size {
                    return None;
                }
                if buf.size() < n {
                    *buf = buffer(
                        device,
                        "current two-stage storage",
                        n.next_power_of_two()
                            .min(limits.max_storage_buffer_binding_size)
                            .min(limits.max_buffer_size),
                        buf.usage(),
                    );
                }
            }
            queue.write_buffer(&split.bins, 0, bins);
        }
        let mut uniform = [0u8; 80];
        for (dst, value) in uniform[..64]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(p.to_cols_array())
        {
            dst.copy_from_slice(&value.to_le_bytes());
        }
        for (dst, value) in uniform[64..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip([size.x, size.y, count, 0])
        {
            dst.copy_from_slice(&value.to_le_bytes());
        }
        queue.write_buffer(&self.view, 0, &uniform);
        queue.write_buffer(&self.candidates, 0, candidates);
        if let Some((sample, _)) = project_sample {
            let split = self.split.as_ref()?;
            split.project.dispatch(
                ctx,
                "project current static bounds once",
                &[
                    (0, self.view.as_entire_binding()),
                    (4, split.regions.as_entire_binding()),
                    (5, split.descriptors.as_entire_binding()),
                    (6, self.candidates.as_entire_binding()),
                    (7, split.bins.as_entire_binding()),
                ],
                groups,
                self.times.as_ref().filter(|_| sample).map(|(q, _)| (q, 4)),
            );
        }
        Some(Work { tiles, groups })
    }
    pub fn classify(
        &self,
        ctx: &mut RenderContext,
        depth: &wgpu::TextureView,
        work: Work,
        stage: Option<Stage>,
        sample: bool,
    ) -> (Buffer, Option<Buffer>) {
        let times = self.times.as_ref().filter(|_| sample);
        self.tiles.dispatch(
            ctx,
            "reduce current static group depth",
            &[
                (0, wgpu::BindingResource::TextureView(depth)),
                (1, self.minima.as_entire_binding()),
            ],
            work.tiles,
            times.map(|(q, _)| (q, 0)),
        );
        let args = if let Some(stage) = stage {
            let split = self.split.as_ref().expect("upload verified split support");
            let args = stage.buffer(&split.early_args, &self.args);
            split.classify.dispatch(
                ctx,
                "classify current projected groups",
                &[
                    (0, self.view.as_entire_binding()),
                    (2, self.minima.as_entire_binding()),
                    (3, args.as_entire_binding()),
                    (4, split.regions.as_entire_binding()),
                ],
                work.groups,
                times.map(|(q, _)| (q, 2)),
            );
            args
        } else {
            self.groups.dispatch(
                ctx,
                "write current static group arguments",
                &[
                    (0, self.view.as_entire_binding()),
                    (1, self.candidates.as_entire_binding()),
                    (2, self.minima.as_entire_binding()),
                    (3, self.args.as_entire_binding()),
                ],
                work.groups,
                times.map(|(q, _)| (q, 2)),
            );
            &self.args
        };
        if let Some((q, buf)) = times {
            ctx.command_encoder().resolve_query_set(
                q,
                0..if stage.is_some() { 6 } else { 4 },
                buf,
                0,
            );
        }
        (args.clone(), times.map(|(_, buf)| buf.clone()))
    }

    pub(super) fn sync_rows(
        &mut self,
        device: &RenderDevice,
        queue: &RenderQueue,
        rows: &bevy::pbr::StaticDescriptorRows,
        deadline: std::time::Instant,
    ) -> Option<Upload> {
        let start = std::time::Instant::now();
        let s = self.split.as_mut()?;
        let n = rows.count() as u64 * 32;
        let limit = device
            .limits()
            .max_storage_buffer_binding_size
            .min(device.limits().max_buffer_size);
        if n > limit {
            return None;
        }
        if s.descriptors.size() < n {
            s.descriptors = buffer(
                device,
                "resident static bounds",
                n.next_power_of_two().min(limit),
                U::STORAGE | U::COPY_DST,
            );
            s.revisions.clear();
        }
        s.revisions.resize(rows.pages().len(), 0);
        let mut upload = Upload::default();
        let mut i = 0;
        while i < rows.pages().len() {
            if s.revisions[i] == rows.pages()[i] {
                i += 1;
                continue;
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            let first = i;
            // Limit individual queue writes to 64 KiB so a cold stream can yield.
            while i < rows.pages().len() && i - first < 32 && s.revisions[i] != rows.pages()[i] {
                i += 1;
            }
            let bytes = rows.page_bytes(first..i);
            queue.write_buffer(
                &s.descriptors,
                (first * bevy::pbr::StaticDescriptorRows::PAGE * 32) as u64,
                bytes,
            );
            s.revisions[first..i].copy_from_slice(&rows.pages()[first..i]);
            upload.bytes += bytes.len() as u64;
            upload.calls += 1;
        }
        upload.cpu = start.elapsed();
        upload.resident_bytes = s.descriptors.size();
        Some(upload)
    }
    pub(super) fn uploaded(&self, rows: &bevy::pbr::StaticDescriptorRows, id: u32) -> bool {
        self.split
            .as_ref()
            .is_some_and(|s| page_current(&s.revisions, rows.pages(), id))
    }
}

fn page_current(uploaded: &[u64], rows: &[u64], id: u32) -> bool {
    let page = id as usize / bevy::pbr::StaticDescriptorRows::PAGE;
    uploaded
        .get(page)
        .zip(rows.get(page))
        .is_some_and(|(a, b)| *b != 0 && a == b)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_unuploaded_page_leaves_independent_current_alpha_ranges_admitted() {
        let width = bevy::pbr::StaticDescriptorRows::PAGE as u32;
        let upload = [4, 3];
        let source = [4, 5, 6];
        assert!(!page_current(&upload, &source, width + 7));
        assert!(!page_current(&upload, &source, 2 * width));
        assert!(page_current(&upload, &source, 4));
        assert!(!page_current(&[0], &[0], 4));
    }
}
