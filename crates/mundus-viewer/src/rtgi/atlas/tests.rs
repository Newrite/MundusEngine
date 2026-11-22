use super::*;
#[test]
fn allocation_has_six_lobes_and_no_host_upload() {
    let i = image([3, 5, 7]);
    assert_eq!(
        i.texture_descriptor.size,
        wgpu::Extent3d {
            width: 3,
            height: 10,
            depth_or_array_layers: 21
        }
    );
    assert_eq!(
        i.texture_descriptor.format,
        wgpu::TextureFormat::Rgba16Float
    );
    assert_eq!(i.texture_descriptor.mip_level_count, 1);
    assert!(i.texture_descriptor.usage.contains(
        wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::STORAGE_BINDING
    ));
    assert!(i.data.is_none());
}
#[test]
fn changed_physical_texture_or_view_cannot_reuse_a_generation() {
    let old = Physical::test_value();
    let next = Physical::test_value();
    assert!(old.same_binding(old.texture, old.view));
    assert!(!old.same_binding(next.texture, old.view));
    assert!(!old.same_binding(old.texture, next.view));
    assert_eq!(old.receipt(42).job, 42);
    assert!(!old.matches(None));
}

/// Exercise both real command paths on dirty storage, including the last texel of a partial workgroup.
#[test]
#[ignore = "requires the native Vulkan measurement slot"]
fn native_full_zero_on_dirty_rgba16f_texture() -> Result<(), Box<dyn std::error::Error>> {
    use bevy::{render::renderer::RenderDevice, tasks::block_on};
    use std::{sync::mpsc, time::Duration};
    use wgpu::util::DeviceExt;
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    for features in [wgpu::Features::empty(), wgpu::Features::CLEAR_TEXTURE] {
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..default()
        }))?;
        if !adapter.features().contains(features) {
            continue;
        }
        let (raw, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_features: features,
            ..default()
        }))?;
        let device = RenderDevice::new(raw);
        let raw = device.wgpu_device();
        let init = Zero::new(&device);
        let data = image([3, 5, 7]);
        let size = data.texture_descriptor.size;
        let row = (size.width * 8) as usize;
        let dirty = vec![0x3c; row * size.height as usize * size.depth_or_array_layers as usize];
        let tex = raw.create_texture_with_data(
            &queue,
            &data.texture_descriptor,
            wgpu::util::TextureDataOrder::default(),
            &dirty,
        );
        let view = tex.create_view(&Default::default());
        let pitch = 256u32;
        let capture_bytes = u64::from(pitch * size.height * size.depth_or_array_layers);
        let read = raw.create_buffer(&wgpu::BufferDescriptor {
            label: Some("RTGI zero control"),
            size: 2 * capture_bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = raw.create_command_encoder(&Default::default());
        let capture = |encoder: &mut wgpu::CommandEncoder, offset: u64| {
            encoder.copy_texture_to_buffer(
                tex.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &read,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(pitch),
                        rows_per_image: Some(size.height),
                    },
                },
                size,
            );
        };
        capture(&mut encoder, 0);
        let path = init.encode(&device, &mut encoder, &tex, &view);
        assert_eq!(
            path,
            if features.is_empty() {
                "storage_zero"
            } else {
                "clear_texture"
            }
        );
        capture(&mut encoder, capture_bytes);
        let submitted = queue.submit([encoder.finish()]);
        let (tx, rx) = mpsc::channel();
        read.slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        raw.poll(wgpu::PollType::Wait {
            submission_index: Some(submitted),
            timeout: Some(Duration::from_secs(5)),
        })?;
        rx.recv_timeout(Duration::from_secs(5))??;
        let mapped = read.slice(..).get_mapped_range()?;
        let (before, after) = mapped.split_at(capture_bytes as usize);
        for (part, expected) in [(before, 0x3c), (after, 0)] {
            for scanline in part.chunks_exact(pitch as usize) {
                assert!(
                    scanline[..row].iter().all(|&b| b == expected),
                    "{path}: expected {expected:#04x} in every meaningful component"
                );
            }
        }
    }
    Ok(())
}
