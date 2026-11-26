//! Physical storage for logical static placement pages.
use super::*;
use offset_allocator::{Allocation, Allocator};
use std::sync::Weak;

/// Packs ordinary logical pages into shared, budgeted model slabs.
/// Slabs follow their live page plans, including plans awaiting extraction.
pub struct StaticMeshPagePool {
    budget: Arc<DedicatedGpuBudget>,
    slabs: Mutex<Vec<Weak<ModelSlab>>>,
}

struct ModelSlab {
    count: u32,
    budget: Arc<DedicatedGpuBudget>,
    rows: Mutex<Allocator>,
    backing: ManagedPage,
}

pub(super) struct ModelPageAllocation {
    slab: Arc<ModelSlab>,
    allocation: Allocation,
}

impl StaticMeshPagePool {
    /// Share the render owner's physical memory admission and retirement queue.
    pub fn new(budget: Arc<DedicatedGpuBudget>) -> Self {
        Self {
            budget,
            slabs: Mutex::default(),
        }
    }

    pub(super) fn allocate(&self, count: u32, capacity: u32) -> Option<ModelPageAllocation> {
        debug_assert!(count > 0 && count <= capacity);
        let mut slabs = self
            .slabs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut previous_capacity = 0;
        slabs.retain(|slab| slab.strong_count() != 0);
        for weak in slabs.iter().rev() {
            let Some(slab) = weak.upgrade() else {
                continue;
            };
            previous_capacity = previous_capacity.max(slab.count);
            if slab.count > capacity {
                continue;
            }
            let allocation = slab
                .rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .allocate_within(count, slab.count);
            if let Some(allocation) = allocation {
                return Some(ModelPageAllocation { slab, allocation });
            }
        }

        let stride = StaticMeshInstances::instance_stride();
        // Growth is a granularity, bounded to keep detached pages from pinning
        // large amounts of unused backing. Large pages use their actual size.
        let growth_limit = ((2 * 1024 * 1024 / stride) as u32).min(capacity);
        let preferred = count
            .saturating_mul(4)
            .max(previous_capacity.saturating_mul(2))
            .min(growth_limit)
            .max(count);
        let (count_in_slab, reservation) = self
            .budget
            .reserve(u64::from(preferred) * stride)
            .map(|permit| (preferred, permit))
            .or_else(|| {
                (preferred > count)
                    .then(|| self.budget.reserve(u64::from(count) * stride))
                    .flatten()
                    .map(|permit| (count, permit))
            })?;
        let mut rows = Allocator::with_max_allocs(count_in_slab, count_in_slab + 1);
        let allocation = rows
            .allocate_within(count, count_in_slab)
            .expect("new model slab fits its first page");
        let slab = Arc::new(ModelSlab {
            count: count_in_slab,
            budget: self.budget.clone(),
            rows: Mutex::new(rows),
            backing: ManagedPage::new(reservation),
        });
        slabs.push(Arc::downgrade(&slab));
        Some(ModelPageAllocation { slab, allocation })
    }
}

impl ModelPageAllocation {
    pub(super) fn offset(&self) -> u32 {
        self.allocation.offset
    }

    pub(super) fn occupancy(&self) -> StaticMeshBacking {
        StaticMeshBacking {
            identity: self.slab.backing.identity,
            live_pages: Arc::strong_count(&self.slab),
            bytes: u64::from(self.slab.count) * StaticMeshInstances::instance_stride(),
        }
    }

    pub(super) fn buffer(&self, device: &RenderDevice, bytes: &Arc<AtomicU64>) -> Buffer {
        self.slab.backing.buffer(
            device,
            &BufferDescriptor {
                label: Some("static mesh model slab"),
                size: u64::from(self.slab.count) * StaticMeshInstances::instance_stride(),
                usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
            bytes,
        )
    }
}

impl Drop for ModelPageAllocation {
    fn drop(&mut self) {
        let allocation = self.allocation;
        if self.slab.backing.buffer.get().is_none() {
            self.slab
                .rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .free(allocation);
        } else {
            let slab = Arc::downgrade(&self.slab);
            self.slab.budget.recycle_after_use(move || {
                if let Some(slab) = slab.upgrade() {
                    slab.rows
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .free(allocation);
                }
            });
        }
    }
}
