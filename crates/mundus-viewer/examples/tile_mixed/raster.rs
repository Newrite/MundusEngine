use super::{Control, TILE_SIDE, input::Case, readback, tile_pipeline};
use bevy::pbr::ShadowOverlayView;
use bevy::{
    prelude::default,
    render::{render_resource::Texture, renderer::RenderContext},
};
use wgpu::util::DeviceExt;

const STAGING_LIMIT: u64 = 16 << 20;

pub(super) struct Proof {
    pub map: readback::PendingMap,
    pub triangles: [[u32; 2]; 2],
    pub bytes: u64,
}

pub(super) fn encode(
    ctx: &mut RenderContext,
    stock: &Texture,
    view: &ShadowOverlayView,
    data: &Case,
    effective: [usize; 2],
    control: Control,
) -> Result<([String; 2], Proof), &'static str> {
    let bytes = data
        .geometry
        .iter()
        .try_fold(readback::STAGING_BYTES + 256, |sum, mesh| {
            sum.checked_add(mesh.vertices.len() as u64 * 20 + mesh.indices.len() as u64 * 4)
        })
        .filter(|&bytes| bytes <= STAGING_LIMIT)
        .ok_or("mixed depth staging exceeds its byte limit")?;
    let render_device = ctx.render_device().clone();
    let device = render_device.wgpu_device();
    let pipeline = tile_pipeline::depth_pipeline(device);
    let instance_rows = data.affines.map(|affine| {
        let [x, y, z, offset] = [
            affine.matrix3.x_axis,
            affine.matrix3.y_axis,
            affine.matrix3.z_axis,
            affine.translation,
        ];
        std::array::from_fn::<_, 3, _>(|row| [x[row], y[row], z[row], offset[row]])
    });
    let clip = upload(
        device,
        &view
            .clip_from_world
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
        wgpu::BufferUsages::UNIFORM,
    );
    let poses = upload(
        device,
        &floats(instance_rows.into_iter().flatten().flatten()),
        wgpu::BufferUsages::STORAGE,
    );
    let indices = upload(
        device,
        &[0_u32, 1]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
        wgpu::BufferUsages::STORAGE,
    );
    let pose_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("mixed-tier packed C3 poses"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: clip.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: poses.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: indices.as_entire_binding(),
            },
        ],
    });
    let cutoff = upload(
        device,
        &floats([-1., 0., 0., 0.]),
        wgpu::BufferUsages::UNIFORM,
    );
    let dummy = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("mixed-tier opaque fallback alpha"),
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let dummy_view = dummy.create_view(&default());
    let sampler = device.create_sampler(&default());
    let opaque = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("mixed-tier packed C3 opaque material"),
        layout: &pipeline.get_bind_group_layout(1),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: cutoff.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&dummy_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
        ],
    });
    let meshes = data.geometry.each_ref().map(|mesh| {
        let vertex = floats(
            mesh.vertices
                .iter()
                .flat_map(|vertex| vertex.position.into_iter().chain(vertex.uv)),
        );
        let index = mesh
            .indices
            .iter()
            .copied()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        (
            upload(device, &vertex, wgpu::BufferUsages::VERTEX),
            upload(device, &index, wgpu::BufferUsages::INDEX),
        )
    });
    let targets = [(); 2].map(|_| {
        render_device.create_texture(&wgpu::TextureDescriptor {
            label: Some("mixed-tier packed C3 depth"),
            size: wgpu::Extent3d {
                width: TILE_SIDE,
                height: TILE_SIDE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
    });
    let private = targets
        .each_ref()
        .map(|texture| texture.create_view(&default()));
    let stock_view = stock.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2),
        aspect: wgpu::TextureAspect::DepthOnly,
        base_array_layer: view.layer,
        array_layer_count: Some(1),
        ..default()
    });
    let ids = targets
        .each_ref()
        .map(|texture| format!("{:?}", texture.id()));
    let queries = device.create_query_set(&wgpu::QuerySetDescriptor {
        label: Some("mixed-tier packed C3 timestamps"),
        ty: wgpu::QueryType::Timestamp,
        count: 4,
    });
    let mut negative = effective;
    if matches!(control, Control::WrongTier) {
        negative[1] = 0;
    }
    let mut triangles = [[0; 2]; 2];
    for (pass, tiers) in [effective, negative].into_iter().enumerate() {
        let mut render = ctx
            .command_encoder()
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("mixed-tier packed C3 depth raster"),
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &private[pass],
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: Some(wgpu::RenderPassTimestampWrites {
                    query_set: &queries,
                    beginning_of_pass_write_index: Some(pass as u32 * 2),
                    end_of_pass_write_index: Some(pass as u32 * 2 + 1),
                }),
                ..default()
            });
        render.set_pipeline(&pipeline);
        render.set_bind_group(0, &pose_group, &[]);
        render.set_bind_group(1, &opaque, &[]);
        for (i, tier) in tiers.into_iter().enumerate() {
            let (vertices, indices) = &meshes[tier];
            let count = if pass == 1 && i == 1 && matches!(control, Control::WrongRange) {
                3
            } else {
                data.tiers[tier].indices
            };
            triangles[pass][i] = count / 3;
            render.set_vertex_buffer(0, vertices.slice(..));
            render.set_index_buffer(indices.slice(..), wgpu::IndexFormat::Uint32);
            render.draw_indexed(0..count, 0, i as u32..i as u32 + 1);
        }
    }
    let map = readback::encode(ctx, [&stock_view, &private[0], &private[1]], &queries);
    Ok((
        ids,
        Proof {
            map,
            triangles,
            bytes,
        },
    ))
}

fn upload(device: &wgpu::Device, contents: &[u8], usage: wgpu::BufferUsages) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("mixed-tier packed C3 data"),
        contents,
        usage,
    })
}

fn floats(values: impl IntoIterator<Item = f32>) -> Vec<u8> {
    values.into_iter().flat_map(f32::to_le_bytes).collect()
}
