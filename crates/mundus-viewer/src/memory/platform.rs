use super::{RenderAdapter, Sample, Segment};

pub(super) fn sample(adapter: &RenderAdapter) -> Sample {
    let mut host = sysinfo::System::new();
    host.refresh_memory();
    let host_available = (host.total_memory() > 0).then(|| {
        let available = host.available_memory();
        host.cgroup_limits()
            .map_or(available, |group| available.min(group.free_memory))
    });
    let info = adapter.get_info();
    let local = match info.backend {
        #[cfg(any(
            windows,
            target_os = "linux",
            target_os = "android",
            target_os = "freebsd"
        ))]
        wgpu::Backend::Vulkan => vulkan(adapter),
        #[cfg(windows)]
        wgpu::Backend::Dx12 => dx12(adapter),
        _ => None,
    };
    Sample {
        local,
        host_available,
        unified: info.device_type == wgpu::DeviceType::IntegratedGpu,
    }
}

#[cfg(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd"
))]
fn vulkan(adapter: &RenderAdapter) -> Option<Segment> {
    use ash::{ext::memory_budget, vk};

    // SAFETY: The adapter guard keeps the native instance and physical device
    // alive. This function only reads device properties and destroys nothing.
    let adapter = unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }?;
    let shared = adapter.shared_instance();
    if shared.instance_api_version() < vk::API_VERSION_1_1
        || !adapter
            .physical_device_capabilities()
            .supports_extension(memory_budget::NAME)
    {
        return None;
    }
    let mut budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
    let mut properties = vk::PhysicalDeviceMemoryProperties2::default().push_next(&mut budget);
    // SAFETY: The function is available on this instance version, the device
    // belongs to this instance, and every output in the chain is live and writable.
    unsafe {
        shared
            .raw_instance()
            .get_physical_device_memory_properties2(adapter.raw_physical_device(), &mut properties);
    }
    let memory = properties.memory_properties;
    // Select the primary device-local heap by its physical size. BAR and host
    // heaps describe different allocation pools and must not enlarge this grant.
    let (index, _) = memory
        .memory_heaps_as_slice()
        .iter()
        .enumerate()
        .filter(|(_, heap)| heap.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL))
        .max_by_key(|(_, heap)| heap.size)?;
    (budget.heap_budget[index] != 0).then_some(Segment {
        budget: budget.heap_budget[index],
        usage: budget.heap_usage[index],
    })
}

#[cfg(windows)]
fn dx12(adapter: &RenderAdapter) -> Option<Segment> {
    use windows::Win32::Graphics::Dxgi::DXGI_MEMORY_SEGMENT_GROUP_LOCAL;

    // SAFETY: The guard keeps the chosen DXGI adapter alive throughout the
    // read-only query. The native adapter and its resources remain owned by wgpu.
    let adapter = unsafe { adapter.as_hal::<wgpu::hal::api::Dx12>() }?;
    let info = adapter
        .raw_adapter()
        .query_video_memory_info(DXGI_MEMORY_SEGMENT_GROUP_LOCAL)
        .ok()?;
    (info.Budget != 0).then_some(Segment {
        budget: info.Budget,
        usage: info.CurrentUsage,
    })
}
