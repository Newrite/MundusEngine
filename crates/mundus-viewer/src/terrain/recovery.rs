//! A render-only sample image cannot be re-extracted on a replacement device.
//! Revoke the old draw owners before motion and let ordinary source admission
//! rebuild the current packed or editor terrain with fresh asset identities.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(crate) struct Devices {
    current: Option<(RenderDevice, RenderQueue)>,
    draining: Vec<(RenderDevice, Arc<AtomicBool>)>,
}

#[derive(SystemParam)]
pub(crate) struct DeviceRecovery<'w, 's> {
    device: Option<Res<'w, RenderDevice>>,
    queue: Option<Res<'w, RenderQueue>>,
    devices: Local<'s, Devices>,
    images: Option<ResMut<'w, Assets<Image>>>,
    materials: Option<ResMut<'w, Assets<SurfaceMaterial>>>,
}

impl DeviceRecovery<'_, '_> {
    pub(super) fn replacement(&mut self) -> Option<Arc<AtomicBool>> {
        for (device, _) in &self.devices.draining {
            // The normal frame loop no longer submits or polls the old device.
            let _ = device.poll(wgpu::PollType::Poll);
        }
        self.devices
            .draining
            .retain(|(_, done)| !done.load(Ordering::Acquire));
        let (device, queue) = (self.device.as_deref()?, self.queue.as_deref()?);
        // RenderCreation::Manual may install the same raw device again. Bevy
        // still recreates its render-asset maps on that generation change.
        let resources_changed = self.device.as_ref().is_some_and(|d| d.is_changed())
            || self.queue.as_ref().is_some_and(|q| q.is_changed());
        if !resources_changed
            && self
                .devices
                .current
                .as_ref()
                .is_some_and(|(last, _)| last.wgpu_device() == device.wgpu_device())
        {
            return None;
        }
        let (old_device, old_queue) = self
            .devices
            .current
            .replace((device.clone(), queue.clone()))?;
        let done = Arc::new(AtomicBool::new(false));
        let signal = done.clone();
        old_queue.on_submitted_work_done(move || signal.store(true, Ordering::Release));
        self.devices.draining.push((old_device, done.clone()));
        Some(done)
    }

    pub(super) fn revoke(&mut self, surface: &mut RetiredSurface, done: &Arc<AtomicBool>) {
        surface.revoke(
            self.images.as_deref_mut(),
            self.materials.as_deref_mut(),
            done,
        );
    }
}

impl RetiredSurface {
    pub(super) fn revoke(
        &mut self,
        images: Option<&mut Assets<Image>>,
        materials: Option<&mut Assets<SurfaceMaterial>>,
        done: &Arc<AtomicBool>,
    ) {
        let surface = self;
        if surface.previous_device.is_some() {
            return;
        }
        // Remove the source before RenderStartup re-extracts old IDs. Its
        // render-asset reset drains both the old GPU map and pending uploads.
        if let Some(images) = images {
            images.remove(surface.samples);
        }
        if let Some(materials) = materials {
            materials.remove(surface.material);
        }
        surface.unused_extracted = true;
        surface.previous_device = Some(done.clone());
    }
}

impl TerrainStream {
    pub(super) fn replace_device(
        &mut self,
        stream: &mut Stream,
        commands: &mut Commands,
        mut revoke: impl FnMut(&mut RetiredSurface),
    ) -> io::Result<()> {
        self.overview.reset_device(commands)?;
        let mut lost = Vec::new();
        for (name, room) in &mut self.rooms {
            stream.reset_terrain_device(name, room.root);
            for (_, page) in std::mem::take(&mut room.pages) {
                commands.entity(page.entity).try_despawn();
                lost.push(page.coarse);
                if let Some(fine) = page.fine {
                    lost.push(fine.allocation);
                }
            }
            for parked in std::mem::take(&mut room.dormant).into_values() {
                if let Some(grass) = parked.grass {
                    commands.entity(grass).try_despawn();
                }
                lost.push(parked.allocation);
            }
            if let Some(bootstrap) = room.bootstrap.take() {
                lost.extend(bootstrap.into_allocations());
            }
            lost.extend(std::mem::take(&mut room.edits.staged).into_values());
            lost.extend(std::mem::take(&mut room.live.staged).into_values());
            room.live.reset_device();
            room.edits.reset_device();
            room.bootstrap =
                (room.source.is_editor() && !room.source.local()).then(Bootstrap::default);
            room.failed_coarse.clear();
            room.failed = false;
            room.ready = false;
            room.near_changed = true;
            room.recovering_device = true;
            room.direct_overview_step = None;
        }
        let pending = |mut job: Job| match job.stage {
            Stage::Reading(_) => {
                job.stale = true;
                Ok(job)
            }
            Stage::Uploading { buffers, .. } => Err(Allocation {
                request: job.request,
                buffers,
            }),
        };
        if let Some(job) = self.job.take() {
            match pending(job) {
                Ok(job) => self.job = Some(job),
                Err(a) => lost.push(a),
            }
        }
        for job in std::mem::take(&mut self.coarse_jobs) {
            match pending(job) {
                Ok(job) => self.coarse_jobs.push_back(job),
                Err(a) => lost.push(a),
            }
        }
        for allocation in lost {
            self.retire(allocation, "device_retire")?;
        }
        for retired in &mut self.retired {
            revoke(&mut retired.surface);
        }
        self.overview.revoke_retired(revoke);
        self.reserved = self.retired.iter().map(|r| r.request.cost.gpu).sum::<u64>()
            + self
                .job
                .iter()
                .chain(&self.coarse_jobs)
                .map(|j| j.request.cost.gpu)
                .sum::<u64>();
        self.device_limit = 0;
        self.prefetch_heading = None;
        self.coarse_recovery = None;
        self.motion_budget = None;
        self.admission_dirty = true;
        self.needs_work = true;
        self.residency_scan = ResidencyScan::default();
        Ok(())
    }
}
