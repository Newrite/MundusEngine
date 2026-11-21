//! Read the actual rigid and Wilderness pixels in each eye when the fixture takes a screenshot.
use super::{Proof, Stage};
use bevy::{
    core_pipeline::{Core3d, Core3dSystems, prepass::ViewPrepassTextures},
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, RenderApp,
        camera::ExtractedCamera,
        renderer::{RenderContext, ViewQuery},
    },
};

#[test]
fn stock_gbuffer_pixel_reader_validates() {
    use wgpu::naga::{
        front::wgsl::parse_str,
        valid::{Capabilities, ValidationFlags, Validator},
    };
    let module = parse_str(include_str!("gbuffer.wgsl")).unwrap();
    Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&module)
        .unwrap();
}

pub(super) fn install(app: &mut App) {
    app.sub_app_mut(RenderApp)
        .init_resource::<Shot>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Core3d,
            sample
                .after(Core3dSystems::Prepass)
                .before(Core3dSystems::MainPass),
        );
}

#[derive(Resource, Default)]
struct Shot(Option<Stage>);

fn extract(main: Res<MainWorld>, mut shot: ResMut<Shot>) {
    shot.0 = main
        .get_resource::<Proof>()
        .and_then(|p| p.requested.then_some(p.stage));
}

fn sample(
    view: ViewQuery<(&ExtractedCamera, &ViewPrepassTextures)>,
    shot: Res<Shot>,
    mut last: Local<[Option<Stage>; 2]>,
    mut pipeline: Local<Option<wgpu::ComputePipeline>>,
    mut context: RenderContext,
) {
    let Some(stage) = shot.0 else { return };
    let (camera, textures) = view.into_inner();
    let eye = camera.order;
    let Some(last) = usize::try_from(eye).ok().and_then(|eye| last.get_mut(eye)) else {
        return;
    };
    if *last == Some(stage) {
        return;
    }
    *last = Some(stage);
    let Some(depth) = textures.depth_only_view() else {
        error!("fixture missing copied depth eye={eye} stage={stage:?}");
        return;
    };
    let (Some(gbuffer), Some(id)) = (&textures.deferred, &textures.deferred_lighting_pass_id)
    else {
        info!("fixture gbuffer absent eye={eye} stage={stage:?}");
        return;
    };
    let device = context.render_device().wgpu_device();
    let pipeline = pipeline.get_or_insert_with(|| {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fixture G-buffer pixels"),
            source: wgpu::ShaderSource::Wgsl(include_str!("gbuffer.wgsl").into()),
        });
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("fixture G-buffer pixels"),
            layout: None,
            module: &shader,
            entry_point: Some("main"),
            compilation_options: default(),
            cache: None,
        })
    });
    const BYTES: u64 = 48;
    let buffer = |usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fixture G-buffer pixels"),
            size: BYTES,
            usage,
            mapped_at_creation: false,
        })
    };
    let output = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
    let readback = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
    let texture = |binding, view| wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    };
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("fixture stock G-buffer and lighting ID"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            texture(0, &gbuffer.texture.default_view),
            texture(1, &id.texture.default_view),
            texture(2, depth),
            wgpu::BindGroupEntry {
                binding: 3,
                resource: output.as_entire_binding(),
            },
        ],
    });
    let encoder = context.command_encoder();
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("fixture G-buffer pixels"),
            ..default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(2, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, BYTES);
    let mapped = readback.clone();
    encoder.map_buffer_on_submit(&readback, wgpu::MapMode::Read, .., move |result| {
        if let Err(error) = result {
            error!("fixture G-buffer map error: {error}");
            return;
        }
        let Ok(bytes) = mapped.slice(..).get_mapped_range() else {
            error!("fixture G-buffer missing mapped range");
            return;
        };
        for (surface, pixel) in ["rigid", "terrain"].into_iter().zip(bytes.as_chunks::<24>().0) {
            let mut u = pixel.as_chunks::<4>().0.iter().copied().map(u32::from_le_bytes);
            let gbuffer: [u32; 4] = std::array::from_fn(|_| u.next().unwrap());
            let id = u.next().unwrap();
            let depth = f32::from_bits(u.next().unwrap());
            info!("fixture gbuffer eye={eye} stage={stage:?} surface={surface} words={gbuffer:?} id={id} depth={depth}");
        }
        drop(bytes);
        mapped.unmap();
    });
}
