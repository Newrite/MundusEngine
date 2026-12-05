//! The rasterized surface is a scheduling hint. The page, terrain draw and ray
//! generations are still checked independently before lighting can be published.
use crate::{
    Pilot,
    render::{MainEye, viewport_depth::ViewportDepth},
    stream::Stream,
};
use bevy::{camera::visibility::RenderLayers, prelude::*};
use mundus_world::PlacementPages;
use serde::Deserialize;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    viewport_uv: [f32; 2],
    sample_period_ms: u32,
    /// Also read this physical control pixel and the receiver from the pre-DLAA HDR target.
    hdr_control_pixel: Option<[u32; 2]>,
    /// Zero only this runtime probe's RGB term during a paired HDR control run.
    #[serde(default)]
    hdr_mute_probe_rgb: bool,
    /// Read the standard deferred material and exact active ambient-cube texture at both pixels.
    #[serde(default)]
    pub(super) hdr_deferred_probe: bool,
    pub(super) hdr_capture_phase_count: Option<std::num::NonZeroUsize>,
    max_age_ms: u32,
}

impl Settings {
    pub(super) fn request_pixel(
        self,
        depth: &mut ViewportDepth,
        eye: Entity,
        after_generation: Option<u64>,
    ) -> u64 {
        depth.submit_viewport(
            eye,
            Vec2::from_array(self.viewport_uv),
            self.hdr_control_pixel.map(UVec2::from_array),
            after_generation,
        )
    }

    pub(super) fn max_age(self) -> Duration {
        Duration::from_millis(self.max_age_ms.into())
    }

    pub(super) fn probe_intensity(self) -> f32 {
        if self.hdr_mute_probe_rgb { 0. } else { 1. }
    }

    pub fn valid(self) -> bool {
        self.viewport_uv.into_iter().all(|x| (0.0..1.).contains(&x))
            && ((!self.hdr_mute_probe_rgb
                && !self.hdr_deferred_probe
                && self.hdr_capture_phase_count.is_none())
                || self.hdr_control_pixel.is_some())
            && self.sample_period_ms > 0
            && self.max_age_ms >= self.sample_period_ms
    }
}

struct Owner {
    eye: Entity,
    root: Entity,
    source: Arc<PlacementPages>,
    room_revision: u64,
    crossing: u32,
    space: String,
    layers: RenderLayers,
}

/// The sample age starts at submission, including GPU and extraction latency.
#[derive(Resource, Default)]
pub(super) struct Receiver {
    owner: Option<Owner>,
    pending: Option<(u64, Instant)>,
    sample: Option<(Vec3, Instant)>,
    /// Last measured opaque surface inside the currently admitted field. Its
    /// original depth submission time caps the entire wait for that field.
    anchor: Option<(u64, Vec3, Instant)>,
    scheduled: Option<Instant>,
}

impl Receiver {
    pub(super) fn eye(&self) -> Option<Entity> {
        self.owner.as_ref().map(|owner| owner.eye)
    }

    pub fn target(&self) -> Option<Vec3> {
        self.sample.map(|(p, _)| p)
    }

    pub(super) fn supports(&self, revision: u64) -> bool {
        self.anchor.is_some_and(|(id, ..)| id == revision)
    }

    /// Returns the original depth submission, scoped to the published exterior owner.
    /// An eye can retain a sample from a different field from its latest request.
    pub(super) fn diagnostic_anchor(
        &self,
        volume: &super::Owner,
        field_revision: u64,
        input: &super::exterior::Input,
    ) -> Option<(Vec3, Instant)> {
        let owner = self.owner.as_ref()?;
        let (revision, point, submitted) = self.anchor?;
        let (key, _) = input.terrain.as_ref()?;
        (revision == field_revision
            && revision == volume.exterior_revision
            && owner.eye == volume.eye
            && owner.space == volume.space
            && owner.root == key.root
            && owner.room_revision == volume.revision
            && owner.crossing == volume.crossing
            && Arc::ptr_eq(&owner.source, &input.source)
            && owner
                .layers
                .iter()
                .filter(|l| *l != 0)
                .eq(volume.layers.iter().filter(|l| *l != 0))
            && input.region.field.contains(point.to_array()))
        .then_some((point, submitted))
    }

    fn refresh_anchor(
        &mut self,
        field: Option<(u64, mundus_world::Bounds)>,
        previous: Option<(Vec3, Instant)>,
        valid: impl Fn(Vec3, Instant) -> bool,
    ) {
        self.anchor = field.and_then(|(revision, bounds)| {
            [
                self.sample,
                previous,
                self.anchor
                    .filter(|(id, ..)| *id == revision)
                    .map(|(_, p, t)| (p, t)),
            ]
            .into_iter()
            .flatten()
            .find(|&(p, t)| bounds.contains(p.to_array()) && valid(p, t))
            .map(|(p, t)| (revision, p, t))
        });
    }

    fn collect(&mut self, result: crate::render::viewport_depth::DepthResult) {
        if let Some((expected, submitted)) = self.pending
            && expected == result.id
        {
            self.pending = None;
            self.sample = result.world.map(|point| (point, submitted));
        }
    }
}

fn visible(point: Vec3, view_from_world: Mat4, projection: &Projection) -> bool {
    let p = view_from_world.transform_point3(point);
    let clip = projection.get_clip_from_view() * p.extend(1.);
    clip.is_finite()
        && clip.w > 0.
        && clip.x.abs() <= clip.w
        && clip.y.abs() <= clip.w
        && (0.0..=clip.w).contains(&clip.z)
        && -p.z <= projection.far()
}

pub(super) fn update(
    mut receiver: ResMut<Receiver>,
    mut depth: ResMut<ViewportDepth>,
    rt: Res<super::Runtime>,
    exterior: Res<super::exterior::Exterior>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    eyes: Query<(Entity, &Camera, &Projection, &Transform, &RenderLayers), With<MainEye>>,
) {
    let layers = stream.layers(&pilot.space).with(0);
    let Some(((root, source), (eye, _, projection, pose, _))) =
        stream.placement_page_source(&pilot.space).zip(
            eyes.single()
                .ok()
                .filter(|(_, c, _, _, l)| c.is_active && **l == layers),
        )
    else {
        if receiver.owner.is_some() {
            *receiver = Receiver::default();
            depth.clear();
        }
        return;
    };
    let revision = stream.room_revision(&pilot.space);
    if receiver.owner.as_ref().is_none_or(|o| {
        o.eye != eye
            || o.root != root
            || !Arc::ptr_eq(&o.source, source)
            || o.room_revision != revision
            || o.crossing != pilot.crossings
            || o.space != pilot.space
            || o.layers != layers
    }) {
        depth.clear();
        *receiver = Receiver {
            owner: Some(Owner {
                eye,
                root,
                source: source.clone(),
                room_revision: revision,
                crossing: pilot.crossings,
                space: pilot.space.clone(),
                layers,
            }),
            ..default()
        };
    }
    let settings = rt.settings.receiver.unwrap();
    let now = Instant::now();
    let max_age = settings.max_age();
    let view_from_world = pose.to_matrix().inverse();
    let result = depth.take_result();
    let previous = receiver.sample;
    if let Some(result) = result {
        receiver.collect(result);
    }
    let valid = |p, t| now.duration_since(t) <= max_age && visible(p, view_from_world, projection);
    if receiver.sample.is_some_and(|(p, t)| !valid(p, t)) {
        receiver.sample = None;
    }
    receiver.refresh_anchor(
        exterior
            .ready
            .as_ref()
            .map(|i| (exterior.serial, i.region.field)),
        previous,
        valid,
    );
    if let Some(result) = result {
        debug!(
            "ray_irradiance receiver_sample id={} eye={:?} world={:?} depth={:?} accepted={:?} age_ms={:?}",
            result.id,
            pose.translation,
            result.world,
            result.depth,
            receiver.target(),
            receiver
                .sample
                .map(|(_, t)| now.duration_since(t).as_millis())
        );
    }
    if receiver
        .pending
        .is_some_and(|(_, t)| now.duration_since(t) > max_age)
    {
        depth.clear();
        receiver.pending = None;
    }
    let cadence = Duration::from_millis(settings.sample_period_ms.into());
    if receiver.pending.is_none()
        && receiver
            .scheduled
            .is_none_or(|t| now.duration_since(t) >= cadence)
    {
        let id = settings.request_pixel(&mut depth, eye, None);
        receiver.pending = Some((id, now));
        receiver.scheduled = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn muting_probe_rgb_requires_an_explicit_hdr_pair() {
        let mut settings = Settings {
            viewport_uv: [0.5; 2],
            sample_period_ms: 1,
            max_age_ms: 1,
            hdr_control_pixel: None,
            hdr_mute_probe_rgb: false,
            hdr_deferred_probe: false,
            hdr_capture_phase_count: None,
        };
        assert!(settings.valid());
        assert_eq!(settings.probe_intensity(), 1.);
        settings.hdr_mute_probe_rgb = true;
        assert!(!settings.valid());
        settings.hdr_control_pixel = Some([0, 0]);
        assert!(settings.valid());
        assert_eq!(settings.probe_intensity(), 0.);
    }

    #[test]
    fn unrelated_samples_coalesce_without_extending_an_old_visible_surface() {
        let start = Instant::now();
        let lifetime = Duration::from_millis(600);
        let field = mundus_world::Bounds {
            min: [0.; 3],
            max: [64.; 3],
        };
        let original = (Vec3::splat(30.), start);
        let mut receiver = Receiver::default();
        for (elapsed, x, held) in [(107, 70., true), (500, 136., true), (601, 200., false)] {
            let now = start + Duration::from_millis(elapsed);
            receiver.sample = Some((Vec3::new(x, 30., 30.), now));
            receiver.refresh_anchor(
                Some((7, field)),
                (elapsed == 107).then_some(original),
                |_, t| now.duration_since(t) <= lifetime,
            );
            assert_eq!(receiver.supports(7), held);
            assert_eq!(receiver.target().unwrap().x, x);
        }
        receiver.refresh_anchor(Some((7, field)), Some(original), |_, _| true);
        receiver.refresh_anchor(Some((8, field)), None, |_, _| true);
        assert!(!receiver.supports(8));
        receiver.refresh_anchor(Some((7, field)), Some(original), |_, _| true);
        receiver.refresh_anchor(Some((7, field)), None, |_, _| false);
        assert!(!receiver.supports(7));
    }

    #[test]
    fn late_readback_cannot_repopulate_a_replaced_receiver_and_sky_withdraws() {
        use crate::render::viewport_depth::DepthResult;
        let now = Instant::now();
        let sample = |id| DepthResult {
            id,
            submitted_render_frame: Some(10),
            raster_shadow_filter: None,
            placement_prepass_depth: None,
            raw_placement_tag: None,
            placement_tag: None,
            depth: Some(0.5),
            world: Some(Vec3::Z),
        };
        let mut receiver = Receiver {
            pending: Some((2, now)),
            ..default()
        };
        receiver.collect(sample(1));
        assert!(receiver.target().is_none());
        receiver.collect(sample(2));
        assert_eq!(receiver.sample, Some((Vec3::Z, now)));
        receiver.pending = Some((3, now));
        receiver.collect(DepthResult {
            id: 3,
            submitted_render_frame: Some(11),
            raster_shadow_filter: None,
            placement_prepass_depth: None,
            raw_placement_tag: None,
            placement_tag: None,
            depth: Some(0.),
            world: None,
        });
        assert!(receiver.target().is_none());
    }

    #[test]
    fn receiver_can_survive_camera_motion_but_not_a_turn_or_the_far_plane() {
        let projection = Projection::Perspective(PerspectiveProjection {
            far: 100.,
            ..default()
        });
        let point = Vec3::new(0., 1., -32.);
        assert!(visible(point, Mat4::from_translation(Vec3::X), &projection));
        assert!(!visible(
            point,
            Mat4::from_rotation_y(std::f32::consts::PI),
            &projection
        ));
        assert!(!visible(point * 4., Mat4::IDENTITY, &projection));
    }
}
