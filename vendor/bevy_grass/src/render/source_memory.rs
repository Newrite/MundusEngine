//! The three dedicated storage bindings of the shared field tables.
use bevy::log::debug;
use bevy::render::{
    dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation},
    render_resource::{Buffer, BufferDescriptor, BufferUsages},
    renderer::RenderDevice,
};

use super::memory::GrassMemory;

pub(super) struct SourceBuffer {
    pub buffer: Buffer,
    pub version: Option<u64>,
    _lease: Option<DedicatedGpuReservation>,
}

#[derive(Default)]
pub(super) struct SourceBuffers {
    pub fields: Option<SourceBuffer>,
    pub chunks: Option<SourceBuffer>,
    pub scene: Option<SourceBuffer>,
}

fn replacements(sizes: [u64; 3], capacities: [u64; 3]) -> [Option<u64>; 3] {
    std::array::from_fn(|i| (sizes[i] > capacities[i]).then_some(sizes[i]))
}

fn reserve_replacements(
    growth: [Option<u64>; 3],
    budget: Option<&DedicatedGpuBudget>,
) -> Option<[Option<DedicatedGpuReservation>; 3]> {
    let mut leases = [None, None, None];
    if let Some(budget) = budget {
        for (slot, bytes) in leases.iter_mut().zip(growth) {
            if let Some(bytes) = bytes {
                *slot = Some(budget.reserve(bytes)?);
            }
        }
    }
    Some(leases)
}

impl SourceBuffers {
    fn slots(&mut self) -> [&mut Option<SourceBuffer>; 3] {
        [&mut self.fields, &mut self.chunks, &mut self.scene]
    }

    /// Reserve every growing descriptor before changing any binding. Other
    /// views and visibility-only revisions reuse the same physical capacity.
    pub fn prepare(
        &mut self,
        sizes: [u64; 3],
        device: &RenderDevice,
        memory: Option<&GrassMemory>,
    ) -> bool {
        let slots = self.slots();
        let capacities = slots
            .each_ref()
            .map(|s| s.as_ref().map_or(0, |s| s.buffer.size()));
        let growth = replacements(sizes, capacities);
        let Some(leases) = reserve_replacements(growth, memory.map(|m| &m.0)) else {
            // Obsolete undersized descriptors cannot service the new cut.
            // Free overlap so a later admission can succeed after the fence.
            for (slot, grow) in slots.into_iter().zip(growth) {
                if grow.is_some() {
                    slot.take();
                }
            }
            return false;
        };
        for (i, ((slot, size), mut lease)) in slots.into_iter().zip(growth).zip(leases).enumerate()
        {
            let Some(size) = size else { continue };
            if let Some(lease) = &mut lease {
                lease.begin_allocation();
            }
            let mut usage = BufferUsages::STORAGE | BufferUsages::COPY_DST;
            if cfg!(test) && i == 2 {
                usage |= BufferUsages::COPY_SRC;
            }
            let label = ["grass_fields", "grass_chunks", "grass_masks_and_heights"][i];
            let buffer = device.create_buffer(&BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            });
            if let Some(lease) = &mut lease {
                let retired = buffer.clone();
                let id = buffer.id();
                lease.destroy_after_use(move || {
                    retired.destroy();
                    debug!(
                        label,
                        ?id,
                        size,
                        "destroyed grass source backing at queue fence"
                    );
                });
                lease.confirm();
                debug!(label, ?id, size, "admitted grass source backing");
            }
            *slot = Some(SourceBuffer {
                buffer,
                version: None,
                _lease: lease,
            });
        }
        true
    }

    /// Largest dormant descriptor first. The shared pressure projection is
    /// updated on retirement, while its actual bytes stay charged to the fence.
    pub fn reclaim(&mut self, memory: &GrassMemory) {
        if memory.0.pressure() == 0 {
            return;
        }
        let mut slots = self.slots();
        slots.sort_unstable_by_key(|slot| {
            std::cmp::Reverse(slot.as_ref().map_or(0, |s| s.buffer.size()))
        });
        for slot in slots {
            if memory.0.pressure() == 0 {
                break;
            }
            slot.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu_layout::{ChunkGpu, FieldGpu};
    use bevy::render::{dedicated_memory::DedicatedGpuLease, render_resource::ShaderType};
    use std::sync::{Arc, Mutex};

    #[test]
    fn source_descriptor_bytes_match_shader_array_strides() {
        assert_eq!(FieldGpu::min_size().get(), size_of::<FieldGpu>() as u64);
        assert_eq!(ChunkGpu::min_size().get(), size_of::<ChunkGpu>() as u64);
        assert_eq!(size_of::<u32>(), size_of::<f32>());
    }

    struct Unused(Arc<Mutex<Vec<u64>>>);
    impl DedicatedGpuLease for Unused {
        fn confirm(&mut self) {
            panic!("nothing has been allocated")
        }
        fn retire(&mut self) {
            panic!("unused permits cancel without a fence")
        }
    }
    impl Drop for Unused {
        fn drop(&mut self) {
            self.0.lock().unwrap().push(0);
        }
    }

    #[test]
    fn source_growth_reuses_existing_backing_and_cancels_partial_admission() {
        let sizes = [1024, 2048, 65536];
        assert_eq!(replacements(sizes, [4096, 2048, 131072]), [None; 3]);
        let growth = replacements(sizes, [0, 2048, 32768]);
        assert_eq!(growth, [Some(1024), None, Some(65536)]);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let reserve = calls.clone();
        let budget = DedicatedGpuBudget::new(
            move |bytes| {
                reserve.lock().unwrap().push(bytes);
                (bytes <= 1024).then(|| Box::new(Unused(reserve.clone())) as _)
            },
            || 0,
        );
        assert!(reserve_replacements(growth, Some(&budget)).is_none());
        assert_eq!(*calls.lock().unwrap(), [1024, 65536, 0]);
    }
}
