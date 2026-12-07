use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Instant,
};

use bevy::{
    prelude::*,
    render::{
        render_phase::TrackedRenderPass,
        render_resource::{Buffer, RenderPipeline},
        renderer::RenderDevice,
        sync_world::RenderEntity,
    },
};
use bevy_egui::{
    egui,
    render::{EguiBevyPaintCallback, EguiBevyPaintCallbackImpl, EguiPipelineKey},
};

use super::spatial::{Class, Map};

#[derive(Default)]
pub(super) struct Overlay {
    request: Option<u64>,
    size: egui::Vec2,
    edges: Vec<(Class, [Vec2; 2])>,
    mesh: Option<Arc<Mesh>>,
}

impl Overlay {
    pub(super) fn paint(
        &mut self,
        request: u64,
        map: &Map,
        rect: egui::Rect,
    ) -> Option<egui::epaint::PaintCallback> {
        if self.request != Some(request) || self.size != rect.size() {
            self.request = Some(request);
            let size = rect.size();
            // A new statistics receipt can describe exactly the same projected
            // geometry. Compare only what is painted, including the draw order.
            if self.size != size || !map.paint_edges().eq(self.edges.iter().copied()) {
                self.size = size;
                self.edges.clear();
                self.edges.extend(map.paint_edges());
                self.mesh = Mesh::new(request, size, &self.edges).map(Arc::new);
            }
        }
        let mesh = self.mesh.as_ref()?.clone();
        Some(EguiBevyPaintCallback::new_paint_callback(rect, Paint(mesh)))
    }
}

struct Mesh {
    pending: Mutex<Option<egui::Mesh>>,
}

impl Mesh {
    fn new(request: u64, size: egui::Vec2, edges: &[(Class, [Vec2; 2])]) -> Option<Self> {
        let started = Instant::now();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        let mut mesh = egui::Mesh::default();
        for &(class, edge) in edges {
            super::ui::add_edge(&mut mesh, edge, class, rect, false);
        }
        if mesh.indices.is_empty() {
            return None;
        }
        for vertex in &mut mesh.vertices {
            vertex.pos.x = vertex.pos.x * (2. / size.x) - 1.;
            vertex.pos.y = 1. - vertex.pos.y * (2. / size.y);
        }
        debug!(
            request,
            vertices = mesh.vertices.len(),
            indices = mesh.indices.len(),
            mesh_cpu_us = started.elapsed().as_micros(),
            "prepared Editor overlay geometry"
        );
        Some(Self {
            pending: Mutex::new(Some(mesh)),
        })
    }
}

struct Buffers {
    vertices: Buffer,
    indices: Buffer,
    count: u32,
}

#[derive(Resource, Default)]
pub(super) struct Prepared {
    pipelines: HashMap<EguiPipelineKey, RenderPipeline>,
    buffers: HashMap<usize, (Weak<Mesh>, Buffers)>,
}

impl Prepared {
    pub(super) fn retire(&mut self) {
        self.buffers
            .retain(|_, (owner, _)| owner.strong_count() > 0);
    }
}

struct Paint(Arc<Mesh>);

impl EguiBevyPaintCallbackImpl for Paint {
    fn update(
        &self,
        _: egui::PaintCallbackInfo,
        _: RenderEntity,
        key: EguiPipelineKey,
        world: &mut World,
    ) {
        world.init_resource::<Prepared>();
        world.resource_scope(|world, mut prepared: Mut<Prepared>| {
            let device = world.resource::<RenderDevice>();
            prepared
                .pipelines
                .entry(key)
                .or_insert_with(|| pipeline(device, key));
            let id = Arc::as_ptr(&self.0) as usize;
            prepared.buffers.entry(id).or_insert_with(|| {
                let mut pending = self.0.pending.lock().expect("overlay buffer mutex");
                let mesh = pending
                    .take()
                    .expect("first preparation owns the CPU overlay geometry");
                let mut vertex_data = Vec::with_capacity(mesh.vertices.len() * 12);
                for vertex in &mesh.vertices {
                    vertex_data.extend(vertex.pos.x.to_le_bytes());
                    vertex_data.extend(vertex.pos.y.to_le_bytes());
                    vertex_data.extend(vertex.color.to_array());
                }
                let index_data: Vec<_> = mesh
                    .indices
                    .iter()
                    .flat_map(|index| index.to_le_bytes())
                    .collect();
                let vertices = device.create_buffer_with_data(&wgpu::util::BufferInitDescriptor {
                    label: Some("Editor spatial overlay vertices"),
                    contents: &vertex_data,
                    usage: wgpu::BufferUsages::VERTEX,
                });
                let indices = device.create_buffer_with_data(&wgpu::util::BufferInitDescriptor {
                    label: Some("Editor spatial overlay indices"),
                    contents: &index_data,
                    usage: wgpu::BufferUsages::INDEX,
                });
                debug!(
                    vertex_bytes = vertex_data.len(),
                    index_bytes = index_data.len(),
                    "uploaded Editor overlay geometry"
                );
                (
                    Arc::downgrade(&self.0),
                    Buffers {
                        vertices,
                        indices,
                        count: mesh.indices.len() as u32,
                    },
                )
            });
        });
    }

    fn render<'pass>(
        &self,
        _: egui::PaintCallbackInfo,
        pass: &mut TrackedRenderPass<'pass>,
        _: RenderEntity,
        key: EguiPipelineKey,
        world: &'pass World,
    ) {
        let Some(prepared) = world.get_resource::<Prepared>() else {
            return;
        };
        let Some(pipeline) = prepared.pipelines.get(&key) else {
            return;
        };
        let Some((_, mesh)) = prepared.buffers.get(&(Arc::as_ptr(&self.0) as usize)) else {
            return;
        };
        pass.set_render_pipeline(pipeline);
        pass.set_vertex_buffer(0, mesh.vertices.slice(..));
        pass.set_index_buffer(mesh.indices.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..mesh.count, 0, 0..1);
    }
}

fn pipeline(device: &RenderDevice, key: EguiPipelineKey) -> RenderPipeline {
    let shader = device
        .wgpu_device()
        .create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Editor spatial overlay shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("overlay.wgsl").into()),
        });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("Editor spatial overlay"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vertex"),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: 12,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Unorm8x4],
            })],
            compilation_options: default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fragment"),
            targets: &[Some(wgpu::ColorTargetState {
                format: key.target_format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: default(),
        }),
        primitive: default(),
        depth_stencil: None,
        multisample: default(),
        multiview_mask: None,
        cache: None,
    })
}
