use bevy_ecs::{entity::Entity, resource::Resource};
use bevy_render::render_resource::{ComputePipelineId, SamplerId, TextureId, TextureViewId};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Optional reuse for a single atmosphere camera that owns its generated cubemap.
/// GPU callbacks publish a result only after its commands completed on the queue.
#[derive(Resource, Default)]
pub struct AtmosphereEnvironmentReuse {
    pub(crate) epoch: u64,
    pub(crate) lut: Option<(Entity, SkyInputs)>,
    capture: Option<Publication<CaptureKey>>,
    filtered: Option<Publication<FilterKey>>,
    last_writer: Option<u64>,
    last_encoded_epoch: u64,
    pub(crate) filter_job: Option<FilterKey>,
    pub(crate) filter_hit: bool,
    generation: u64,
    capture_action: &'static str,
    filter_action: &'static str,
}

struct Publication<K> {
    key: K,
    done: Arc<AtomicBool>,
}

impl<K: PartialEq> Publication<K> {
    fn matches(slot: &Option<Self>, key: &K) -> bool {
        slot.as_ref()
            .is_some_and(|p| &p.key == key && p.done.load(Ordering::Acquire))
    }

    fn issue(slot: &mut Option<Self>, key: K) -> Arc<AtomicBool> {
        if slot.as_ref().is_none_or(|p| p.key != key) {
            *slot = Some(Self {
                key,
                done: Arc::new(AtomicBool::new(false)),
            });
        }
        slot.as_ref().unwrap().done.clone()
    }
}

#[cfg_attr(test, derive(Clone))]
#[derive(PartialEq)]
pub(crate) struct SkyInputs {
    pub uniforms: Vec<u8>,
    pub world_position: [u32; 3],
    pub lights: Vec<[u32; 6]>,
    pub resources: SkyBindings,
    pub pipelines: [ComputePipelineId; 3],
}

#[derive(Clone, PartialEq)]
pub(crate) struct SkyBindings {
    pub medium: [TextureViewId; 2],
    pub samplers: [SamplerId; 2],
    pub sky_lut: TextureId,
}

#[cfg_attr(test, derive(Clone))]
#[derive(PartialEq)]
pub(crate) struct CaptureKey {
    pub owner: Entity,
    pub source: TextureId,
    pub size: bevy_math::UVec2,
    pub pipeline: ComputePipelineId,
    pub sky: SkyInputs,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct FilterBindings {
    pub sh_pipelines: Option<[ComputePipelineId; 3]>,
    pub source: TextureId,
    pub outputs: [TextureId; 2],
    pub output_views: [TextureViewId; 2],
    pub intermediate: TextureId,
    pub sampler: SamplerId,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct FilterKey {
    pub owner: Entity,
    pub generation: u64,
    pub bindings: FilterBindings,
    pub pipelines: [ComputePipelineId; 5],
}

/// Producer coordinates and directional lights for a cubemap consumed by the pre-graph filter.
pub struct AtmosphereSourceObservation<'a> {
    pub filter_epoch: u64,
    pub source_epoch: u64,
    pub generation: u64,
    pub world_position: [f32; 3],
    /// IEEE-754 bits of dir_to_light.xyz and scene-linear colour.rgb for each light.
    pub directional_lights: &'a [[u32; 6]],
}

impl AtmosphereEnvironmentReuse {
    pub fn actions(&self) -> [&'static str; 2] {
        [self.capture_action, self.filter_action]
    }

    /// Values consumed by the preceding graph writer, before this frame writes its cubemap.
    pub fn preceding_source(
        &self,
        owner: Entity,
        texture: TextureId,
    ) -> Option<AtmosphereSourceObservation<'_>> {
        let key = &self.capture.as_ref()?.key;
        (self.last_writer == self.epoch.checked_sub(1)
            && key.owner == owner
            && key.source == texture)
            .then(|| AtmosphereSourceObservation {
                filter_epoch: self.epoch,
                source_epoch: self.last_encoded_epoch,
                generation: self.generation,
                world_position: key.sky.world_position.map(f32::from_bits),
                directional_lights: &key.sky.lights,
            })
    }

    pub(crate) fn begin_frame(&mut self) {
        self.epoch += 1;
        self.lut = None;
        self.filter_job = None;
        self.filter_hit = false;
        self.capture_action = "no_writer";
        self.filter_action = "unready";
    }

    pub(crate) fn invalidate_capture(&mut self) {
        self.capture = None;
        self.last_writer = None;
        self.filtered = None;
        self.capture_action = "ineligible";
    }

    pub(crate) fn observe_capture(&mut self, key: CaptureKey) -> Option<Arc<AtomicBool>> {
        self.last_writer = Some(self.epoch);
        if self.filter_hit && Publication::matches(&self.capture, &key) {
            self.capture_action = "reused";
            return None;
        }
        if self.capture.as_ref().is_none_or(|p| p.key != key) {
            self.generation += 1;
        }
        self.capture_action = "encoded";
        self.last_encoded_epoch = self.epoch;
        Some(Publication::issue(&mut self.capture, key))
    }

    pub(crate) fn plan_filter(
        &mut self,
        entity: Entity,
        bindings: FilterBindings,
        pipelines: [ComputePipelineId; 5],
    ) {
        // Filtering precedes the current graph writer. Consume only the preceding
        // writer's published source, even if the new camera or sun has moved.
        let Some(source) = &self.capture else {
            return;
        };
        if self.last_writer != self.epoch.checked_sub(1)
            || source.key.owner != entity
            || source.key.source != bindings.source
            || !source.done.load(Ordering::Acquire)
        {
            return;
        }
        let key = FilterKey {
            owner: entity,
            generation: self.generation,
            bindings,
            pipelines,
        };
        self.filter_hit = Publication::matches(&self.filtered, &key);
        self.filter_job = Some(key);
        self.filter_action = if self.filter_hit { "reused" } else { "planned" };
    }

    pub(crate) fn filter_matches(
        &self,
        owner: Entity,
        inputs: Option<(u64, FilterBindings)>,
        radiance: ComputePipelineId,
        irradiance: ComputePipelineId,
    ) -> bool {
        self.filter_job.is_some_and(|job| {
            job.owner == owner
                && inputs == Some((self.epoch, job.bindings))
                && job.pipelines[3..] == [radiance, irradiance]
        })
    }

    pub(crate) fn finish_filter(&mut self) -> Option<Arc<AtomicBool>> {
        if let Some(key) = self.filter_job {
            self.filter_action = "encoded";
            Some(Publication::issue(&mut self.filtered, key))
        } else {
            self.filtered = None;
            self.filter_action = "baseline";
            None
        }
    }
}

pub(crate) fn complete_on_queue(
    encoder: &mut bevy_render::render_resource::CommandEncoder,
    publication: Arc<AtomicBool>,
) {
    encoder.on_submitted_work_done(move || publication.store(true, Ordering::Release));
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (CaptureKey, FilterBindings, [ComputePipelineId; 5]) {
        let key = CaptureKey {
            owner: Entity::PLACEHOLDER,
            source: TextureId::new(),
            size: bevy_math::UVec2::splat(128),
            pipeline: ComputePipelineId::new(),
            sky: SkyInputs {
                uniforms: vec![2, 4],
                world_position: [0; 3],
                lights: vec![[7; 6]],
                resources: SkyBindings {
                    medium: [TextureViewId::new(); 2],
                    samplers: [SamplerId::new(); 2],
                    sky_lut: TextureId::new(),
                },
                pipelines: [ComputePipelineId::new(); 3],
            },
        };
        let bindings = FilterBindings {
            sh_pipelines: None,
            source: key.source,
            outputs: [TextureId::new(), TextureId::new()],
            output_views: [TextureViewId::new(), TextureViewId::new()],
            intermediate: TextureId::new(),
            sampler: SamplerId::new(),
        };
        (key, bindings, [ComputePipelineId::new(); 5])
    }

    #[test]
    fn filters_use_previous_submitted_capture_and_hits_require_both_completions() {
        let (key, bindings, pipes) = fixture();
        let mut cache = AtmosphereEnvironmentReuse::default();
        cache.begin_frame();
        let first = cache.observe_capture(key.clone()).unwrap();
        cache.begin_frame();
        cache.plan_filter(key.owner, bindings, pipes);
        assert!(cache.filter_job.is_none());
        assert!(cache.observe_capture(key.clone()).is_some());
        first.store(true, Ordering::Release);
        cache.begin_frame();
        cache.plan_filter(key.owner, bindings, pipes);
        assert_eq!(
            (cache.filter_hit, cache.filter_job.is_some()),
            (false, true)
        );
        let filter = cache.finish_filter().unwrap();
        assert!(cache.observe_capture(key.clone()).is_some());
        filter.store(true, Ordering::Release);
        cache.begin_frame();
        cache.plan_filter(key.owner, bindings, pipes);
        assert!(cache.filter_hit);
        assert!(cache.observe_capture(key.clone()).is_none());
        assert_eq!(cache.actions(), ["reused", "reused"]);

        // A changed sun first filters the old, already valid source, then writes
        // the new capture. The following frame must filter that new generation.
        let mut moved = key.clone();
        moved.sky.lights[0][3] += 1;
        cache.begin_frame();
        cache.plan_filter(key.owner, bindings, pipes);
        assert!(cache.filter_hit);
        cache
            .observe_capture(moved.clone())
            .unwrap()
            .store(true, Ordering::Release);
        cache.begin_frame();
        cache.plan_filter(key.owner, bindings, pipes);
        assert!(!cache.filter_hit);
        let stale_filter = cache.finish_filter().unwrap();
        cache.observe_capture(moved).unwrap();
        let changed_outputs = FilterBindings {
            outputs: [TextureId::new(); 2],
            ..bindings
        };
        cache.begin_frame();
        cache.plan_filter(key.owner, changed_outputs, pipes);
        assert!(!cache.filter_hit);
        let new_filter = cache.finish_filter().unwrap();
        stale_filter.store(true, Ordering::Release);
        assert!(!new_filter.load(Ordering::Acquire));
        assert!(!cache.filter_matches(
            key.owner,
            Some((cache.epoch, bindings)),
            pipes[3],
            pipes[4]
        ));
    }

    #[test]
    fn switching_filters_or_replacing_any_sh_pipeline_invalidates_filtered_data() {
        let (key, cosine, pipes) = fixture();
        let mut cache = AtmosphereEnvironmentReuse::default();
        cache.begin_frame();
        cache
            .observe_capture(key.clone())
            .unwrap()
            .store(true, Ordering::Release);
        let sh = FilterBindings {
            sh_pipelines: Some([ComputePipelineId::new(); 3]),
            ..cosine
        };
        let mut replaced = sh;
        replaced.sh_pipelines.as_mut().unwrap()[1] = ComputePipelineId::new();
        for (bindings, hit) in [
            (cosine, false),
            (sh, false),
            (sh, true),
            (replaced, false),
            (cosine, false),
        ] {
            cache.begin_frame();
            cache.plan_filter(key.owner, bindings, pipes);
            assert_eq!(cache.filter_hit, hit);
            if !hit {
                cache
                    .finish_filter()
                    .unwrap()
                    .store(true, Ordering::Release);
                cache
                    .observe_capture(key.clone())
                    .unwrap()
                    .store(true, Ordering::Release);
            } else {
                assert!(cache.observe_capture(key.clone()).is_none());
            }
        }
    }

    #[test]
    fn proof_reports_the_encoded_source_epoch_and_never_an_unscheduled_writer() {
        let (key, bindings, pipes) = fixture();
        let mut cache = AtmosphereEnvironmentReuse::default();
        cache.begin_frame();
        cache
            .observe_capture(key.clone())
            .unwrap()
            .store(true, Ordering::Release);
        cache.begin_frame();
        assert!(
            cache
                .preceding_source(key.owner, TextureId::new())
                .is_none()
        );
        let source = cache.preceding_source(key.owner, key.source).unwrap();
        assert_eq!((source.source_epoch, source.filter_epoch), (1, 2));
        cache.plan_filter(key.owner, bindings, pipes);
        cache
            .finish_filter()
            .unwrap()
            .store(true, Ordering::Release);
        cache
            .observe_capture(key.clone())
            .unwrap()
            .store(true, Ordering::Release);
        cache.begin_frame();
        cache.plan_filter(key.owner, bindings, pipes);
        assert!(cache.observe_capture(key.clone()).is_none());
        cache.begin_frame();
        let source = cache.preceding_source(key.owner, key.source).unwrap();
        assert_eq!((source.source_epoch, source.filter_epoch), (2, 4));
        cache.begin_frame();
        assert!(cache.preceding_source(key.owner, key.source).is_none());
    }

    #[test]
    fn changed_camera_medium_shader_or_sun_invalidates_a_completed_capture() {
        let (original, _, _) = fixture();
        let mut published = None;
        Publication::issue(&mut published, original.clone()).store(true, Ordering::Release);
        assert!(Publication::matches(&published, &original));
        let mut changes = core::array::from_fn::<_, 7, _>(|_| original.clone());
        changes[0].sky.world_position[1] ^= 1;
        changes[1].sky.lights.clear();
        changes[2].sky.resources.medium[0] = TextureViewId::new();
        changes[3].sky.uniforms[0] ^= 1;
        changes[4].sky.pipelines[0] = ComputePipelineId::new();
        changes[5].pipeline = ComputePipelineId::new();
        changes[6].sky.resources.sky_lut = TextureId::new();
        for changed in changes {
            assert!(!Publication::matches(&published, &changed));
        }
    }

    #[test]
    fn inactive_writer_replaced_source_and_late_callbacks_cannot_publish_new_work() {
        let (key, bindings, pipes) = fixture();
        let mut cache = AtmosphereEnvironmentReuse::default();
        cache.begin_frame();
        let stale_capture = cache.observe_capture(key.clone()).unwrap();
        cache.invalidate_capture();
        let mut replaced = key.clone();
        replaced.source = TextureId::new();
        let replacement = cache.observe_capture(replaced.clone()).unwrap();
        stale_capture.store(true, Ordering::Release);
        assert!(!replacement.load(Ordering::Acquire));
        replacement.store(true, Ordering::Release);
        cache.begin_frame();
        cache.plan_filter(key.owner, bindings, pipes);
        assert!(cache.filter_job.is_none());
        cache.begin_frame();
        cache.plan_filter(
            key.owner,
            FilterBindings {
                source: replaced.source,
                ..bindings
            },
            pipes,
        );
        assert!(cache.filter_job.is_none());
    }
}
